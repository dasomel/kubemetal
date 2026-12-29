//! kagent 진단/설치/에이전트 토글 IPC. `colima.rs`에서 이관됨(D33 작업) — colima 자체의
//! 수명주기(start/stop/status)와는 무관하고, kagent 배포 대상은 활성 `DeployTarget`(D26)이다.

use crate::services::bounded::{
    check_command, full_error, redacted, run_error, shell_command, with_recovery, Helm, Kubectl,
    Op, HELM_LIMIT, WRITE_LIMIT,
};
use serde::Serialize;
use std::time::Duration;
use tauri::{Manager, State};

use crate::commands::deploy_target::{get_deploy_target, kubectl_json};
use crate::commands::mlx::MlxState;
use crate::commands::provision::ensure_namespace;
use crate::services::deploy_operation::{
    acquire_deploy_guard, ensure_confirmed_target, ConfirmedOperationTarget, DeployAction,
    DeployGuardOutcome,
};
use crate::services::kagent_agents::{agent_manifest, TOGGLEABLE_AGENTS};
use crate::services::process::colima_context;
use crate::services::process::resolve_bundled_resource;

/// kagent Helm 릴리스 버전의 단일 출처(D33). `Makefile`의 `kagent-up`도 같은 파일을
/// `$(shell cat ...)`으로 읽는다 — 여기와 Makefile에 버전 리터럴을 각각 박아두면
/// 한쪽만 올라갔을 때 조용히 어긋난다(CLAUDE.md "같은 사실 두 곳" 금지).
const KAGENT_VERSION_RAW: &str = include_str!("../../../scripts/helm/kagent-version.txt");

fn kagent_version() -> &'static str {
    KAGENT_VERSION_RAW.trim()
}

/// kagent가 설치되는 유일한 네임스페이스. `install_kagent`과 `describe_deploy_operation`의
/// InstallKagent 확인 요약(#18 리뷰)이 같은 값을 봐야 한다 — 저장된 `DeployTarget.namespace`와는
/// 무관하며(kagent는 항상 이 네임스페이스), 두 곳에 리터럴을 따로 두지 않는다.
pub const KAGENT_NAMESPACE: &str = "kagent";

/// install_kagent이 대상 컨텍스트를 고르는 규칙 — `context` 인자(KagentOpsView의 kubeconfig
/// 드롭다운 값)가 있으면 그것, 없으면 저장된 `DeployTarget`(D26)의 컨텍스트로 폴백한다.
/// `describe_deploy_operation`의 InstallKagent 확인 요약도 이 함수를 그대로 호출해 두 경로가
/// 어긋나지 않게 한다(#18 리뷰: 요약이 install_kagent와 다른 클러스터/네임스페이스를 보여주던
/// 결함 — D33이 고친 것과 같은 축 혼동).
pub async fn resolve_kagent_install_context(
    app: tauri::AppHandle,
    context: Option<String>,
) -> Result<String, String> {
    match context {
        Some(ctx) => Ok(ctx),
        None => Ok(get_deploy_target(app).await?.context),
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct KagentDiagnosticReport {
    pub target_context: String,
    /// 스택 파드를 조회한 네임스페이스. 화면의 대상 라벨이 쓴다(#376).
    pub stack_namespace: String,
    pub kagent_ready: bool,
    /// kagent 네임스페이스에 파드가 하나라도 있는지 — Ready 여부와 무관한 "설치됐는가" 신호.
    /// 설치 버튼의 프롬프트 표시 조건(`!kagent_installed`)이 이 필드를 쓴다.
    pub kagent_installed: bool,
    pub pod_issues_count: usize,
    pub kagent_pending_pods: usize,
    pub stack_pending_pods: usize,
    /// D63: 설치됐지만 미준비이며, 준비 안 된 파드가 **전부** 정상 기동 대기일 때만 true.
    /// 하나라도 장애 파드가 섞이면 false다 — 장애를 "기동 중"으로 가리지 않는다(D22).
    pub kagent_starting: bool,
    /// D63: 스택 네임스페이스의 미준비 파드가 전부 기동 대기 상태인가(`kagent_starting`과 같은 규칙).
    pub stack_starting: bool,
    pub recent_diagnosis: String,
    pub recommended_action: String,
    pub active_agents: Vec<String>,
    pub available_agents: Vec<String>,
}

/// 파드가 실제로 Ready인지 — phase만으로는 CrashLoopBackOff 파드도 Running으로 보인다.
fn pod_is_ready(pod: &serde_json::Value) -> bool {
    pod["status"]["conditions"]
        .as_array()
        .map(|conds| {
            conds.iter().any(|c| {
                c["type"].as_str() == Some("Ready") && c["status"].as_str() == Some("True")
            })
        })
        .unwrap_or(false)
}

/// kubectl's final error when a kubeconfig credential plugin is missing or fails.
const CREDENTIAL_PLUGIN_ERROR: &str = "Unable to connect to the server: getting credentials:";

/// How kubectl's final error starts when a login is rejected or cannot be renewed.
///
/// A bare `401` is not evidence: kubectl prints none for a rejected token, but its log lines
/// carry microseconds and a pid that can hold those digits, so a refused connection was
/// reported as an expired token (#349).
const AUTH_ERRORS: [&str; 4] = [
    "error: You must be logged in to the server",
    "Unable to connect to the server: remote error: tls: expired certificate",
    "Unable to connect to the server: failed to refresh token:",
    CREDENTIAL_PLUGIN_ERROR,
];

/// kubectl's authentication error, from its first word to the end of the line. Text before it
/// on that line is not kubectl's: a credential plugin may print no trailing newline.
fn auth_error(stderr: &str) -> Option<&str> {
    let start = AUTH_ERRORS.iter().filter_map(|e| stderr.rfind(e)).max()?;
    stderr[start..].lines().next()
}

/// Adds login guidance to an authentication failure and keeps kubectl's own sentence (D22).
/// The rest of stderr is left out: a credential plugin writes there and may print secrets,
/// and this text reaches the UI and the support bundle.
fn explain_kubectl_error(context: &str, err: String) -> String {
    // `kubectl_json` puts its own "kubectl <args> failed: " in front of stderr.
    let stderr = err
        .split_once(" failed: ")
        .map_or(err.as_str(), |(_, stderr)| stderr);
    let Some(sentence) = auth_error(stderr) else {
        return err;
    };
    let cause = if sentence.contains(CREDENTIAL_PLUGIN_ERROR) {
        "자격 증명 플러그인이 실패했습니다. 플러그인이 설치되어 있지 않거나 로그인이 만료되었을 수 있습니다."
    } else {
        "클러스터 인증 토큰이 만료되었거나 로그인 자격 증명이 유효하지 않습니다."
    };
    let omitted = if sentence != stderr {
        "\n(비밀값이 있을 수 있어 나머지 출력은 생략했습니다.)"
    } else {
        ""
    };
    format!(
        "🔒 선택된 Kubeconfig 컨텍스트 [{context}]: {cause}\n\n\
        [해결 방법]\n\
        1. 로컬 K3s 환경을 사용하시려면 상단 Kubeconfig 셀렉터에서 '{managed_context}' 컨텍스트를 선택해 주세요.\n\
        2. 원격/외부 클러스터인 경우 클라우드 CLI(gcloud / aws / kubectl login 등)로 재인증을 수행한 뒤 '진단 다시 실행'을 눌러주세요.\n\n\
        [원본 오류]\n{sentence}{omitted}",
        managed_context = colima_context()
    )
}

async fn get_pods_json(context: &str, namespace: &str) -> Result<serde_json::Value, String> {
    kubectl_json(context, &["get", "pods", "-n", namespace, "-o", "json"])
        .await
        .map_err(|err| explain_kubectl_error(context, err))
}

/// 파드 phase만으로 장애를 단정할 수 있는가.
///
/// 배제식(`phase != "Running" && phase != "Succeeded"`)이 아니라 열거다. 예전 배제식은
/// **`Pending`을 즉시 장애로 셌다** — 프로비저닝 직후에는 모든 파드가 Pending이므로,
/// 정상 기동 중인 클러스터가 "N개 파드 장애"로 보고됐다. 아래 컨테이너 루프가
/// `ContainerCreating`/`PodInitializing`에서 `continue`하지만 그건 상세 문구를 안 붙일 뿐
/// 이미 켜진 `has_issue`를 되돌리지 않았다.
///
/// K8s PodPhase는 Pending/Running/Succeeded/Failed/Unknown 다섯이다. 이 중 그 자체로
/// 실패인 것은 Failed와 Unknown뿐이고, Pending은 `unschedulable_reason`이 따로 본다.
fn phase_is_failing(phase: &str) -> bool {
    matches!(phase, "Failed" | "Unknown")
}

/// 스케줄되지 못한 Pending 파드의 사유. 스케줄 실패는 컨테이너가 생기기 전이라
/// `containerStatuses`에 흔적이 없어, 컨테이너 상태만 보면 통째로 놓친다.
fn unschedulable_reason(pod: &serde_json::Value) -> Option<String> {
    if pod["status"]["phase"].as_str()? != "Pending" {
        return None;
    }
    let conditions = pod["status"]["conditions"].as_array()?;
    let scheduled = conditions
        .iter()
        .find(|c| c["type"].as_str() == Some("PodScheduled"))?;
    if scheduled["status"].as_str()? != "False" {
        return None;
    }
    // 사유는 클러스터가 준 문자열만 쓴다 — 지어내지 않는다(D22).
    let reason = scheduled["reason"].as_str().unwrap_or("PodScheduled=False");
    match scheduled["message"].as_str() {
        Some(message) if !message.is_empty() => Some(format!("{reason}: {message}")),
        _ => Some(reason.to_string()),
    }
}

fn container_statuses_have_waiting_failure(statuses: Option<&Vec<serde_json::Value>>) -> bool {
    statuses.is_some_and(|cs_list| {
        cs_list.iter().any(|cs| {
            cs["state"]["waiting"]
                .as_object()
                .and_then(|w| w.get("reason").and_then(|r| r.as_str()))
                .is_some_and(|reason| {
                    !reason.is_empty()
                        && reason != "ContainerCreating"
                        && reason != "PodInitializing"
                })
        })
    })
}

fn container_statuses_have_startup_waiting(statuses: Option<&Vec<serde_json::Value>>) -> bool {
    statuses.is_some_and(|cs_list| {
        cs_list.iter().any(|cs| {
            cs["state"]["waiting"]
                .as_object()
                .and_then(|w| w.get("reason").and_then(|r| r.as_str()))
                .is_some_and(|reason| reason == "ContainerCreating" || reason == "PodInitializing")
        })
    })
}

/// 기동 대기 중인 정상 파드 수 집계(D63): 이미 Ready이거나 실패(Failed/Unknown/Unschedulable/
/// ImagePullBackOff·CrashLoopBackOff 등)한 파드는 제외하고, 비-Unschedulable `Pending` 및
/// `ContainerCreating`/`PodInitializing` 파드만 센다(D22).
fn pod_is_pending_startup(pod: &serde_json::Value) -> bool {
    if pod_is_ready(pod) {
        return false;
    }
    let phase = pod["status"]["phase"].as_str().unwrap_or("");
    if phase_is_failing(phase) || unschedulable_reason(pod).is_some() {
        return false;
    }
    let cs = pod["status"]["containerStatuses"].as_array();
    let init_cs = pod["status"]["initContainerStatuses"].as_array();
    if container_statuses_have_waiting_failure(cs)
        || container_statuses_have_waiting_failure(init_cs)
    {
        return false;
    }
    phase == "Pending"
        || container_statuses_have_startup_waiting(cs)
        || container_statuses_have_startup_waiting(init_cs)
}

fn count_pending_pods(items: &[serde_json::Value]) -> usize {
    items
        .iter()
        .filter(|pod| pod_is_pending_startup(pod))
        .count()
}

fn all_unready_pods_are_starting(items: &[serde_json::Value]) -> bool {
    items.iter().any(pod_is_pending_startup)
        && items
            .iter()
            .all(|pod| pod_is_ready(pod) || pod_is_pending_startup(pod))
}

/// 스택 네임스페이스 파드 장애 수와 사유.
fn stack_pod_issues(items: &[serde_json::Value]) -> (usize, Vec<String>) {
    let mut pod_issues_count = 0usize;
    let mut issue_details: Vec<String> = Vec::new();

    for pod in items {
        let pod_name = pod["metadata"]["name"].as_str().unwrap_or("unknown");
        let phase = pod["status"]["phase"].as_str().unwrap_or("");
        let mut has_issue = phase_is_failing(phase);
        // `Pending`은 그 자체로 장애가 아니다 — 갓 생성된 파드는 전부 Pending이다. 다만
        // 스케줄되지 못한 Pending은 진짜 장애이고 컨테이너 상태로는 드러나지 않으므로
        // (컨테이너가 아직 없다) 조건을 따로 본다.
        if let Some(reason) = unschedulable_reason(pod) {
            has_issue = true;
            issue_details.push(format!("Pod [{pod_name}] {reason}"));
        }

        for key in ["initContainerStatuses", "containerStatuses"] {
            for cs in pod["status"][key].as_array().into_iter().flatten() {
                if let Some(waiting) = cs["state"]["waiting"].as_object() {
                    let reason = waiting.get("reason").and_then(|r| r.as_str()).unwrap_or("");
                    if reason.is_empty()
                        || reason == "ContainerCreating"
                        || reason == "PodInitializing"
                    {
                        continue;
                    }
                    has_issue = true;
                    let message = waiting
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("(no message)");
                    issue_details.push(format!("Pod [{pod_name}] {reason}: {message}"));
                }
            }
        }

        if has_issue {
            pod_issues_count += 1;
            if issue_details.is_empty() || !issue_details.iter().any(|d| d.contains(pod_name)) {
                issue_details.push(format!("Pod [{pod_name}] phase={phase}"));
            }
        }
    }

    (pod_issues_count, issue_details)
}

/// 진단 결과는 전부 kubectl 실측에서만 파생한다. 조회에 실패하면 에러로 올린다 —
/// "정상"으로 폴백하면 장애를 정상으로 위장하게 된다.
#[tauri::command]
pub async fn get_kagent_diagnostics(
    context: Option<String>,
) -> Result<KagentDiagnosticReport, String> {
    let target_ctx = context.unwrap_or_else(|| colima_context().into());
    let ctx = target_ctx.clone();
    diagnose(target_ctx, move |namespace| {
        let ctx = ctx.clone();
        async move { get_pods_json(&ctx, &namespace).await }
    })
    .await
}

/// `get_kagent_diagnostics`의 본체. `get_pods`(네임스페이스 → 파드 목록 JSON)만 밖에서 받는다.
async fn diagnose<F, Fut>(target_ctx: String, get_pods: F) -> Result<KagentDiagnosticReport, String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    // MLOps 스택 네임스페이스는 대상마다 다르다 — colima는 default, 외부 클러스터는
    // kubemetal이다(D26). "default"로 고정돼 있을 때는 외부 클러스터를 진단해도 스택
    // 파드를 한 건도 못 보고 "0 pod(s)"를 정상처럼 보고했다. D30 기본값인 L1(에이전트
    // 온리)에서는 스택 자체가 없어 0이 맞지만, L2 풀스택 배포에서는 CrashLoopBackOff가
    // 통째로 가려진다.
    //
    // 축은 화면 드롭다운(`context` 인자)이다 — 저장된 대상이 아니다(D33).
    let stack_ns = crate::services::deploy_target::namespace_for_context(&target_ctx);

    // 두 네임스페이스 조회는 서로 무관하므로 동시에 실행한다.
    let (kagent_pods, stack_pods) =
        tokio::join!(get_pods("kagent".to_string()), get_pods(stack_ns.clone()),);

    // kagent 네임스페이스 — 파드가 하나도 없으면 미설치, 있으면 전부 Ready일 때만 ready.
    let kagent_pods = kagent_pods?;
    let kagent_items = kagent_pods["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut active_agents: Vec<String> = Vec::new();
    for pod in kagent_items {
        if !pod_is_ready(pod) {
            continue;
        }
        // Helm 차트/Agent CRD 모두 app.kubernetes.io/name 라벨을 붙인다. 라벨이 없으면
        // 파드 이름을 그대로 쓴다(추측해서 채워 넣지 않는다).
        let name = pod["metadata"]["labels"]["app.kubernetes.io/name"]
            .as_str()
            .or_else(|| pod["metadata"]["name"].as_str())
            .unwrap_or("unknown")
            .to_string();
        if !active_agents.contains(&name) {
            active_agents.push(name);
        }
    }

    let kagent_installed = !kagent_items.is_empty();
    let kagent_ready = kagent_installed && kagent_items.iter().all(pod_is_ready);
    let kagent_pending_pods = count_pending_pods(kagent_items);
    let kagent_starting = all_unready_pods_are_starting(kagent_items);

    // 스택 네임스페이스 파드 장애 탐지 — 원인 문자열은 클러스터가 준 reason/message만 쓴다.
    let stack_pods = stack_pods?;
    let stack_items = stack_pods["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let stack_pending_pods = count_pending_pods(stack_items);
    let stack_starting = all_unready_pods_are_starting(stack_items);

    let (pod_issues_count, issue_details) = stack_pod_issues(stack_items);

    let recent_diagnosis = if pod_issues_count == 0 {
        format!("kubectl measured: context [{target_ctx}] namespace {stack_ns} — no issues among {} pod(s).", stack_items.len())
    } else {
        format!(
            "kubectl measured: {pod_issues_count} pod(s) with issues — {}",
            issue_details.join(" / ")
        )
    };

    // 권고는 "다음에 무엇을 실행하면 원인을 볼 수 있는가"까지만 제시한다.
    // 실제 복구안 생성은 kagent 에이전트의 몫이며, 여기서 결론을 지어내지 않는다.
    let recommended_action = if !kagent_ready {
        format!("kagent namespace is not Ready ({} pod(s)). Run `make kagent-up`, then check with `kubectl --context {target_ctx} get pods -n kagent`.", kagent_items.len())
    } else if pod_issues_count > 0 {
        format!("Check events via kagent UI or `kubectl --context {target_ctx} describe pod <name>`, and request a diagnosis from k8s-agent.")
    } else {
        format!(
            "No further action needed. {} active agent(s) Ready.",
            active_agents.len()
        )
    };

    Ok(KagentDiagnosticReport {
        target_context: target_ctx,
        stack_namespace: stack_ns,
        kagent_ready,
        kagent_installed,
        pod_issues_count,
        kagent_pending_pods,
        stack_pending_pods,
        kagent_starting,
        stack_starting,
        recent_diagnosis,
        recommended_action,
        active_agents,
        available_agents: TOGGLEABLE_AGENTS.iter().map(|s| s.to_string()).collect(),
    })
}

#[tauri::command]
pub async fn toggle_kagent_agent(
    agent_name: String,
    enable: bool,
    context: Option<String>,
) -> Result<String, String> {
    let target_ctx = context.unwrap_or_else(|| colima_context().into());
    toggle_agent(
        &Kubectl::find()?,
        WRITE_LIMIT,
        &target_ctx,
        &agent_name,
        enable,
    )
    .await
}

async fn toggle_agent(
    kubectl: &Kubectl,
    limit: Duration,
    target_ctx: &str,
    agent_name: &str,
    enable: bool,
) -> Result<String, String> {
    let target = format!("{target_ctx}/{KAGENT_NAMESPACE}");
    let check = check_command(&[
        "--context",
        target_ctx,
        "get",
        "agent.kagent.dev",
        agent_name,
        "-n",
        KAGENT_NAMESPACE,
    ]);

    if enable {
        let manifest = agent_manifest(agent_name).ok_or_else(|| {
            format!(
                "Agent [{agent_name}] cannot be installed by this app. Installable: {}",
                TOGGLEABLE_AGENTS.join(", ")
            )
        })?;

        let file_path = std::env::temp_dir().join(format!("kubemetal-{agent_name}.yaml"));
        std::fs::write(&file_path, manifest)
            .map_err(|e| format!("Failed to create manifest temp file: {e}"))?;

        let args = ["--context", target_ctx, "apply", "-f"]
            .map(std::ffi::OsString::from)
            .into_iter()
            .chain([file_path.clone().into_os_string()]);
        let result = kubectl.run(args, None, limit).await.map_err(|e| {
            run_error(
                e,
                "kubectl apply execution failed",
                Op::Apply,
                &target,
                &check,
            )
        });

        let _ = std::fs::remove_file(&file_path);
        let output = result?;

        if !output.status.success() {
            return Err(format!(
                "Agent CRD [{agent_name}] apply failed: {}",
                full_error(&String::from_utf8_lossy(&output.stderr))
            ));
        }

        // kubectl이 돌려준 문장만 전달한다. 파드 기동 여부는 여기서 알 수 없으므로
        // "1/1 Running" 같은 상태를 주장하지 않는다 — 진단 재조회가 실제 상태를 채운다.
        Ok(format!(
            "Agent CRD [{agent_name}] applied to {target}: {}. Check pod startup status via diagnostics re-query.",
            String::from_utf8_lossy(&output.stdout).trim()
        ))
    } else {
        // `--ignore-not-found`: a delete whose first try was cut may already be done.
        let args = [
            "--context",
            target_ctx,
            "delete",
            "agent.kagent.dev",
            agent_name,
            "-n",
            KAGENT_NAMESPACE,
            "--ignore-not-found",
        ];
        let output = kubectl.run(args, None, limit).await.map_err(|e| {
            run_error(
                e,
                "kubectl delete execution failed",
                Op::Delete,
                &target,
                &check,
            )
        })?;

        if !output.status.success() {
            return Err(format!(
                "Agent CRD [{agent_name}] delete failed: {}",
                full_error(&String::from_utf8_lossy(&output.stderr))
            ));
        }

        let said = String::from_utf8_lossy(&output.stdout);
        Ok(match said.trim() {
            "" => format!("Agent CRD [{agent_name}] is not in {target}: nothing to delete."),
            said => format!("Agent CRD [{agent_name}] deleted from {target}: {said}"),
        })
    }
}

/// kagent OCI 차트 저장소. 릴리스명과 차트명이 같아(`kagent`, `kagent-crds`) 인자 하나로 쓴다.
const KAGENT_CHART_BASE: &str = "oci://ghcr.io/kagent-dev/kagent/helm";

/// kagent 차트(`kagent-crds`/`kagent`) helm upgrade 공통 경로 — 버전·네임스페이스·컨텍스트
/// 조립이 같으므로 한 곳에서만 만든다. `install`은 신규 설치(`--install`)와 기존 릴리스
/// 갱신(모델 연계)을 가른다.
async fn helm_upgrade_kagent(
    helm: &Helm,
    context: &str,
    chart: &str,
    values_path: Option<&std::path::Path>,
    install: bool,
) -> Result<String, String> {
    let chart_ref = format!("{KAGENT_CHART_BASE}/{chart}");
    let mut args: Vec<std::ffi::OsString> = vec!["upgrade".into()];
    if install {
        args.push("--install".into());
    }
    args.extend(
        [
            chart,
            &chart_ref,
            "--version",
            kagent_version(),
            "-n",
            KAGENT_NAMESPACE,
        ]
        .map(Into::into),
    );
    if let Some(path) = values_path {
        args.extend(["-f".into(), path.into()]);
    }
    args.extend(["--kube-context", context, "--reuse-values"].map(Into::into));
    helm_output(helm, args, context, chart, HELM_LIMIT).await
}

/// Runs a `helm upgrade` of `chart` and returns what it printed.
async fn helm_output(
    helm: &Helm,
    args: Vec<std::ffi::OsString>,
    context: &str,
    chart: &str,
    limit: Duration,
) -> Result<String, String> {
    let output = helm.run(args, limit).await.map_err(|e| {
        let status = [
            "status",
            chart,
            "-n",
            KAGENT_NAMESPACE,
            "--kube-context",
            context,
        ];
        let error = run_error(
            e,
            &format!("helm upgrade {chart} execution failed"),
            Op::Helm,
            &format!("{context}/{KAGENT_NAMESPACE}"),
            &shell_command("helm", &status),
        );
        with_recovery(error, chart, KAGENT_NAMESPACE, context)
    })?;

    if !output.status.success() {
        return Err(format!(
            "helm upgrade {chart} failed: {}",
            full_error(&String::from_utf8_lossy(&output.stderr))
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// 지정한 컨텍스트에 kagent를 Helm 설치한다. Agent CRD와 달리 클러스터 쪽에 Mac 의존을
/// 만들지 않으므로(에이전트 정의만 생김, 모델 연계는 별도 IPC — D32) L1/L2 게이트를 걸지
/// 않는다(D30 호환).
///
/// `context`는 `get_kagent_diagnostics`/`toggle_kagent_agent`와 같은 축 — KagentOpsView의
/// kubeconfig 선택기 값이다(D33 개정). 같은 패널의 진단은 드롭다운을, 설치만 저장된
/// DeployTarget을 보던 탓에 "narwhal을 보며 설치했는데 colima에 설치되는" 불일치가 있었다.
/// 인자가 없으면 저장된 배포 대상(D26)으로 폴백해 기존 호출자 동작을 유지한다.
///
/// 네임스페이스는 `helm --create-namespace`가 아니라 `kubectl create ns --dry-run=client
/// -o yaml | apply`로 먼저 만든다 — 리포의 `Makefile kagent-up`이 실제로 쓰는 방식이 이것이고,
/// `--create-namespace` 플래그의 동작을 실기기로 확인한 근거가 없어 그 위에 새로 얹지 않는다.
#[tauri::command]
pub async fn install_kagent(
    app: tauri::AppHandle,
    context: Option<String>,
    expected_target: ConfirmedOperationTarget,
) -> Result<String, String> {
    let target_ctx = resolve_kagent_install_context(app.clone(), context).await?;
    ensure_confirmed_target(&expected_target, &target_ctx, KAGENT_NAMESPACE)?;

    let guard = match acquire_deploy_guard(
        DeployAction::InstallKagent,
        &[],
        &target_ctx,
        KAGENT_NAMESPACE,
        expected_target.operation_id.as_deref(),
    )? {
        DeployGuardOutcome::AlreadyCompleted(cached) => return Ok(cached),
        DeployGuardOutcome::Acquired(guard) => guard,
    };

    ensure_namespace(&Kubectl::find()?, &target_ctx, KAGENT_NAMESPACE).await?;

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let values_path = resolve_bundled_resource(&resource_dir, "scripts/helm/kagent-values.yaml");
    if !values_path.is_file() {
        return Err(format!(
            "kagent values file not found: {}",
            values_path.display()
        ));
    }

    // CRD 차트가 먼저다(D33 개정 2). 본 차트의 템플릿에는 Agent/ModelConfig/RemoteMCPServer
    // 같은 kagent.dev 리소스가 들어 있어, CRD가 없는 클러스터에서는 helm이 "no matches for
    // kind ... ensure CRDs are installed first"로 렌더 단계에서 실패한다. colima는 2026-07-23
    // 수동 설치분 CRD가 남아 있어 이 누락이 가려져 있었다(narwhal 실측으로 드러남).
    let helm = Helm::find()?;
    helm_upgrade_kagent(&helm, &target_ctx, "kagent-crds", None, true).await?;

    let stdout =
        helm_upgrade_kagent(&helm, &target_ctx, "kagent", Some(&values_path), true).await?;

    // helm이 실제로 출력한 내용만 인용한다 — 파드가 떴는지는 여기서 알 수 없으므로
    // "설치 완료"를 단정하지 않는다(D22). 실제 상태는 get_kagent_diagnostics 재조회로 확인.
    let res = format!(
        "helm upgrade --install kagent [{target_ctx}] returned: {}",
        summarize_helm_output(&stdout)
    );
    guard.complete(res.clone());
    Ok(res)
}

/// D32(c): Secret/ModelConfig 둘 다 chart가 helm values의 `providers.openAI`에서 만들어낸다
/// (Secret 이름 `kagent-openai`는 우리가 짓지 않는다) — 여기서는 그 결과를 읽기만 한다.
const MODEL_CONFIG_NAME: &str = "default-model-config";

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct KagentServingSummary {
    pub port: u16,
    /// serving.model_path 전체 경로 — basename이 아니다. 서버가 `/v1/models`에 보고하는
    /// 정확한 id와 맞춰야 한다(mistakes-log 2026-07-24: `model: 'mlx'`로 HF repo id로
    /// 오인돼 phone-home한 사고).
    pub model_id: String,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct KagentModelConfigSummary {
    pub base_url: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct KagentModelStatus {
    pub target_context: String,
    pub target_namespace: String,
    pub gate_ok: bool,
    /// 영문 기술 사유(D31 계약의 우발적 오류 상세 계열) — `full_stack_gate()`가 이미 영문.
    pub gate_reason: Option<String>,
    pub serving: Option<KagentServingSummary>,
    pub model_config: Option<KagentModelConfigSummary>,
    /// 프런트가 `kagent.modelStatus.stale.${code}`로 매핑하는 안정 코드(D31). 모두 일치하면
    /// None. 알려진 코드: `not_configured`/`port_mismatch`/`model_mismatch`/
    /// `bridge_port_not_proxied`/`bridge_state_unknown`(브리지 조회 자체가 실패 — 필드는
    /// 일치하지만 실제 유효성은 확인 못함. `not_proxied`와 달리 중립 톤으로 안내).
    pub stale_code: Option<String>,
}

fn expected_base_url(namespace: &str, port: u16) -> String {
    format!("http://mac-gpu-service.{namespace}.svc.cluster.local:{port}/v1")
}

/// ModelConfig의 baseUrl/model이 현재 서빙과 어긋난 지점을 구분한다 — 셋 다 안내 문구가
/// 다르므로(D32 e) 한 뭉치의 "안 맞음"으로 뭉개지 않는다.
fn classify_model_stale(
    base_url: &str,
    model: &str,
    namespace: &str,
    serving_port: u16,
    serving_model: &str,
) -> Option<&'static str> {
    let prefix = format!("http://mac-gpu-service.{namespace}.svc.cluster.local:");
    let Some(after_prefix) = base_url.strip_prefix(&prefix) else {
        // chart 기본값(gpt-* 등 우리 브리지가 아닌 baseUrl)도 여기로 떨어진다.
        return Some("not_configured");
    };
    let observed_port = after_prefix
        .split('/')
        .next()
        .and_then(|p| p.parse::<u16>().ok());
    if observed_port != Some(serving_port) {
        return Some("port_mismatch");
    }
    if model != serving_model {
        return Some("model_mismatch");
    }
    None
}

/// `kubectl get modelconfig` — NotFound는 "미구성" 정보이지 오류가 아니므로 None으로
/// 흡수한다. 그 외 실패(권한/네트워크 등)는 그대로 올린다(D22).
async fn get_model_config_json(
    context: &str,
    namespace: &str,
) -> Result<Option<serde_json::Value>, String> {
    match kubectl_json(
        context,
        &[
            "-n",
            namespace,
            "get",
            "modelconfig",
            MODEL_CONFIG_NAME,
            "-o",
            "json",
        ],
    )
    .await
    {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.contains("NotFound") => Ok(None),
        Err(e) => Err(e),
    }
}

/// `mac-gpu-service`의 실제 배포 형태를 읽어 서빙 포트가 프록시되는지 확인한 결과.
/// `NotApplicable`(ExternalName — 포트 미선언이 설계상 정상)과 `Unknown`(조회 자체가
/// 실패해 판정할 수 없음)을 구분한다 — 둘 다 "문제 없음"으로 뭉개면 조회 실패가
/// "정상"으로 위장된다(D22, 검수 반영).
enum BridgePortCheck {
    NotApplicable,
    Proxied,
    NotProxied,
    Unknown,
}

/// best-effort 조회 — kubectl 실패/파싱 실패는 `Unknown`으로 흡수해 전체 상태 조회
/// 자체는 막지 않지만, 그 실패를 `stale_code=None`(정상)으로 위장하지도 않는다.
async fn check_bridge_port(context: &str, namespace: &str, serving_port: u16) -> BridgePortCheck {
    let Ok(svc) = kubectl_json(
        context,
        &[
            "-n",
            namespace,
            "get",
            "svc",
            "mac-gpu-service",
            "-o",
            "json",
        ],
    )
    .await
    else {
        return BridgePortCheck::Unknown;
    };
    if svc["spec"]["type"].as_str() == Some("ExternalName") {
        return BridgePortCheck::NotApplicable;
    }
    let Some(ports) = svc["spec"]["ports"].as_array() else {
        return BridgePortCheck::Unknown;
    };
    if ports
        .iter()
        .any(|p| p["port"].as_u64() == Some(serving_port as u64))
    {
        BridgePortCheck::Proxied
    } else {
        BridgePortCheck::NotProxied
    }
}

/// 저장된 배포 대상(D26)의 kagent 모델 연계 상태를 실측한다. KagentOpsView의 로컬
/// kubeconfig 선택기와는 무관하다(D32 a) — 대상은 항상 저장된 DeployTarget.
#[tauri::command]
pub async fn get_kagent_model_status(
    app: tauri::AppHandle,
    mlx_state: State<'_, MlxState>,
) -> Result<KagentModelStatus, String> {
    let target = get_deploy_target(app).await?;

    let gate_result = target.full_stack_gate();
    let gate_ok = gate_result.is_ok();
    let gate_reason = gate_result.err();

    let serving = mlx_state
        .serving
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .map(|s| KagentServingSummary {
            port: s.port,
            model_id: s.model_path,
        });

    let model_config_json = get_model_config_json(&target.context, "kagent").await?;
    let model_config = model_config_json
        .as_ref()
        .map(|v| KagentModelConfigSummary {
            base_url: v["spec"]["openAI"]["baseUrl"].as_str().map(str::to_string),
            model: v["spec"]["model"].as_str().map(str::to_string),
        });

    let stale_code = match (&serving, &model_config) {
        (Some(srv), Some(mc)) => {
            let base_url = mc.base_url.clone().unwrap_or_default();
            let model = mc.model.clone().unwrap_or_default();
            match classify_model_stale(
                &base_url,
                &model,
                &target.namespace,
                srv.port,
                &srv.model_id,
            ) {
                Some(code) => Some(code.to_string()),
                None => match check_bridge_port(&target.context, &target.namespace, srv.port).await
                {
                    BridgePortCheck::NotProxied => Some("bridge_port_not_proxied".to_string()),
                    BridgePortCheck::Unknown => Some("bridge_state_unknown".to_string()),
                    BridgePortCheck::Proxied | BridgePortCheck::NotApplicable => None,
                },
            }
        }
        // 서빙이 없으면 비교 기준이 없다 — 프런트는 serving=None을 별도 안내로 다룬다.
        (None, _) => None,
        (Some(_), None) => Some("not_configured".to_string()),
    };

    Ok(KagentModelStatus {
        target_context: target.context,
        target_namespace: target.namespace,
        gate_ok,
        gate_reason,
        serving,
        model_config,
        stale_code,
    })
}

/// YAML 이중따옴표 문자열 안에 안전하게 넣기 위한 최소 이스케이프. `model_id`는
/// 로컬 파일시스템 절대경로라 특수문자가 드물지만, 값을 그대로 리터럴에 꽂지 않는다.
fn yaml_dquote(raw: &str) -> String {
    format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 현재 서빙 중인 모델로 kagent LLM 백엔드를 연결한다. ModelConfig는 helm 소유이므로
/// (D32 보정 1) `kubectl apply`가 아니라 `install_kagent`와 같은 helm upgrade 경로를 쓴다.
/// `--set`으로 baseUrl/model을 넘기면 이스케이프 지뢰가 있어(URL의 `:`, 경로의 `/`) 임시
/// values 파일(-f)로 넘긴다.
#[tauri::command]
pub async fn configure_kagent_model(
    app: tauri::AppHandle,
    mlx_state: State<'_, MlxState>,
) -> Result<String, String> {
    let target = get_deploy_target(app).await?;
    target.full_stack_gate()?;

    let serving = mlx_state
        .serving
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("MLX serving is not running — start serving first")?;

    // D32(c): 모델 id는 serving.model_path 전체 경로 그대로 — basename 금지.
    let model_id = serving.model_path;
    let base_url = expected_base_url(&target.namespace, serving.port);

    let values = format!(
        "providers:\n  default: openAI\n  openAI:\n    apiKey: dummy-local-key-not-used\n    apiKeySecretKey: OPENAI_API_KEY\n    apiKeySecretRef: kagent-openai\n    config:\n      baseUrl: {}\n    model: {}\n    provider: OpenAI\n",
        yaml_dquote(&base_url),
        yaml_dquote(&model_id),
    );

    let values_path = std::env::temp_dir().join("kubemetal-kagent-model-values.yaml");
    std::fs::write(&values_path, &values)
        .map_err(|e| format!("Failed to write kagent model values temp file: {e}"))?;

    let helm = Helm::find()?;
    let result =
        helm_upgrade_kagent(&helm, &target.context, "kagent", Some(&values_path), false).await;
    let _ = std::fs::remove_file(&values_path);
    let stdout = result?;

    // helm이 출력한 내용만 인용한다 — 도달성은 여기서 검증되지 않는다(D22). "연결됨"을
    // 단정하지 않고, 실제 반영 여부는 get_kagent_model_status 재조회로 확인한다.
    Ok(format!(
        "helm upgrade kagent (model config) [{}] returned: {}. Reachability not verified — re-check status.",
        target.context,
        summarize_helm_output(&stdout)
    ))
}

/// helm prints the chart's whole NOTES (about 60 lines for kagent) after an upgrade; shown
/// verbatim it filled the screen, and its port-forward advice (8080) contradicts the app's
/// own kagent UI port (8090, D1). Keep only the facts helm itself reported — the release
/// line and the STATUS / REVISION / NAMESPACE / LAST DEPLOYED fields — quoted, not
/// rephrased (D22). If none of those lines exist, the output is not the shape we expect:
/// return a bounded excerpt of what helm really printed instead of inventing a summary.
fn summarize_helm_output(stdout: &str) -> String {
    const FIELDS: [&str; 4] = ["STATUS:", "REVISION:", "NAMESPACE:", "LAST DEPLOYED:"];
    const EXCERPT_CHARS: usize = 300;
    let mut parts: Vec<&str> = Vec::new();
    for line in stdout.lines().map(str::trim) {
        // NOTES starts the chart's free text; nothing after it is a helm status field.
        if line.starts_with("NOTES:") {
            break;
        }
        if line.starts_with("Release \"") || FIELDS.iter().any(|f| line.starts_with(f)) {
            parts.push(line);
        }
    }
    if parts.is_empty() {
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return "(helm printed no output)".to_string();
        }
        let trimmed = redacted(trimmed);
        let excerpt: String = trimmed.chars().take(EXCERPT_CHARS).collect();
        return if trimmed.chars().count() > EXCERPT_CHARS {
            format!("{excerpt}…")
        } else {
            excerpt
        };
    }
    redacted(&parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real kubectl stderr, captured 2026-12-23 (#349).
    const REFUSED: &str = "kubectl get pods -n kagent -o json failed: E1223 02:55:39.401069   70481 memcache.go:381] \"Couldn't get current server API group list\" err=\"Get \\\"https://127.0.0.1:36443/api?timeout=5s\\\": dial tcp 127.0.0.1:36443: connect: connection refused\"\nThe connection to the server 127.0.0.1:36443 was refused - did you specify the right host or port?";
    const FAILED_PLUGIN: &str = "kubectl get pods -n kagent -o json failed: Unable to connect to the server: getting credentials: exec: executable /bin/sh failed with exit code 1";

    #[test]
    fn a_refused_connection_with_401_in_its_digits_is_not_an_auth_error() {
        for err in [
            REFUSED.to_string(),
            REFUSED.replace("401069", "040153"),
            REFUSED
                .replace("401069", "123456")
                .replace("70481", "14012"),
            REFUSED
                .replace("401069", "123456")
                .replace("36443", "40100"),
        ] {
            assert!(err.contains("401"), "{err}");
            assert_eq!(explain_kubectl_error("ctx", err.clone()), err);
        }
    }

    #[test]
    fn an_auth_error_gets_guidance_and_keeps_kubectls_sentence() {
        for err in [
            "error: You must be logged in to the server (the server has asked for the client to provide credentials)",
            "error: You must be logged in to the server (Unauthorized)",
            "Unable to connect to the server: remote error: tls: expired certificate",
            "Unable to connect to the server: failed to refresh token: oauth2: \"invalid_grant\"",
        ] {
            let explained = explain_kubectl_error("my-ctx", err.to_string());
            assert!(explained.contains("인증 토큰이 만료"), "{explained}");
            assert!(explained.contains("[my-ctx]"), "{explained}");
            assert!(explained.ends_with(err), "{explained}");
            let from_kubectl = format!("kubectl get pods -n kagent -o json failed: {err}");
            assert_eq!(explain_kubectl_error("my-ctx", from_kubectl), explained);
        }
    }

    #[test]
    fn a_failed_credential_plugin_is_named_as_such() {
        let explained = explain_kubectl_error("my-ctx", FAILED_PLUGIN.to_string());
        assert!(
            explained.contains("자격 증명 플러그인이 실패"),
            "{explained}"
        );
        assert!(!explained.contains("인증 토큰이 만료"), "{explained}");
        assert!(explained.ends_with("Unable to connect to the server: getting credentials: exec: executable /bin/sh failed with exit code 1"), "{explained}");
    }

    #[test]
    fn credential_plugin_output_never_reaches_the_message() {
        let sentence = "Unable to connect to the server: getting credentials: exec: executable /bin/sh failed with exit code 1";
        let log = "E1223 03:30:00.000001   1 memcache.go:381] \"Couldn't get current server API group list\" err=\"Get \\\"https://127.0.0.1:9/api\\\": getting credentials: exec: executable /bin/sh failed with exit code 1\"";
        // The plugin may end with a newline, or share kubectl's line, even with a sentence
        // that looks like an authentication error.
        for secret in [
            "{\"token\":\"FAKE-SECRET\"}",
            "You must be logged in, token=FAKE-SECRET",
        ] {
            for err in [
                format!("{secret}\n{sentence}\n{secret}"),
                format!("{secret}{sentence}"),
                format!("{secret}{log}\n{secret}{sentence}"),
                // A plugin that runs kubectl itself: the last error is the real one.
                format!("error: You must be logged in to the server {secret}\n{sentence}"),
            ] {
                let explained =
                    explain_kubectl_error("my-ctx", format!("kubectl get pods failed: {err}"));
                assert!(!explained.contains("FAKE-SECRET"), "{err}\n=> {explained}");
                assert!(
                    explained.contains("getting credentials: exec"),
                    "{explained}"
                );
                assert!(explained.contains("생략"), "{explained}");
            }
        }
    }

    #[test]
    fn a_working_plugins_output_is_cut_from_a_rejected_token_error() {
        let rejected = "error: You must be logged in to the server (Unauthorized)";
        let err = format!("kubectl get pods failed: FAKE-SECRET{rejected}");
        let explained = explain_kubectl_error("my-ctx", err);
        assert!(!explained.contains("FAKE-SECRET"), "{explained}");
        assert!(explained.contains(rejected), "{explained}");
        assert!(explained.contains("생략"), "{explained}");
    }

    #[test]
    fn helm_output_is_reduced_to_the_fields_helm_reported() {
        let out = "Pulled: ghcr.io/kagent-dev/kagent/helm/kagent:0.9.12\nDigest: sha256:ec0d\nRelease \"kagent\" has been upgraded. Happy Helming!\nNAME: kagent\nLAST DEPLOYED: Mon Nov 30 01:13:26 2026\nNAMESPACE: kagent\nSTATUS: deployed\nREVISION: 2\nDESCRIPTION: Upgrade complete\nTEST SUITE: None\nNOTES:\n####\nkubectl -n kagent port-forward service/kagent-ui 8080:8080\nSTATUS: not a real field, it is inside NOTES\n";
        let summary = summarize_helm_output(out);
        assert_eq!(
            summary,
            "Release \"kagent\" has been upgraded. Happy Helming! · LAST DEPLOYED: Mon Nov 30 01:13:26 2026 · NAMESPACE: kagent · STATUS: deployed · REVISION: 2"
        );
        assert!(!summary.contains("8080") && !summary.contains('\n'));
    }

    #[test]
    fn unexpected_helm_output_is_quoted_and_bounded_not_invented() {
        assert_eq!(summarize_helm_output("  \n"), "(helm printed no output)");
        assert_eq!(summarize_helm_output("something else\n"), "something else");
        let long = "x".repeat(1000);
        let s = summarize_helm_output(&long);
        assert_eq!(s.chars().count(), 301);
        assert!(s.ends_with('…'));
    }

    /// 차트의 `modelconfig-secret.yaml`은 `if and $model.apiKeySecretRef $model.apiKey`로
    /// 가드돼 있고 차트 기본 values는 `apiKey`를 주지 않는다. 그래서 우리 values가 이 값을
    /// 넣지 않으면 `kagent-openai` 시크릿이 아예 만들어지지 않고, 에이전트 파드가
    /// `secret "kagent-openai" not found`로 죽는다 — 설치는 "성공"으로 보이는데 에이전트만
    /// 못 뜨는 형태라 원인을 찾기 어렵다(실측 2026-08-06 narwhal, 2026-08-07 카카오 클라우드).
    #[test]
    fn kagent_values_set_provider_api_key_so_the_secret_is_created() {
        const VALUES: &str = include_str!("../../../scripts/helm/kagent-values.yaml");
        let uncommented: String = VALUES
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            uncommented.contains("providers:") && uncommented.contains("apiKey:"),
            "kagent-values.yaml must set providers.openAI.apiKey — without it the chart skips \
             the kagent-openai Secret and every agent pod fails to start"
        );
    }

    #[test]
    fn kagent_version_is_trimmed_and_non_empty() {
        let version = kagent_version();
        assert!(!version.is_empty(), "kagent-version.txt is empty");
        assert_eq!(
            version,
            version.trim(),
            "kagent_version() must strip surrounding whitespace/newline"
        );
    }

    #[test]
    fn expected_base_url_matches_d10_bridge_pattern() {
        assert_eq!(
            expected_base_url("kagent", 8081),
            "http://mac-gpu-service.kagent.svc.cluster.local:8081/v1"
        );
    }

    /// 갓 생성된 파드가 장애로 세어지면 안 된다. 프로비저닝 직후에는 모든 파드가
    /// Pending/ContainerCreating이므로, 예전 배제식은 정상 기동을 "N개 파드 장애"로
    /// 보고했다 — 거짓 경보이고, 거짓 성공의 반대편이다.
    #[test]
    fn pending_pod_is_not_an_issue_by_phase_alone() {
        assert!(
            !phase_is_failing("Pending"),
            "갓 생성된 파드가 장애로 잡힌다"
        );
        assert!(!phase_is_failing("Running"));
        assert!(!phase_is_failing("Succeeded"));
        assert!(phase_is_failing("Failed"));
        assert!(phase_is_failing("Unknown"));
        // 모르는 값은 장애로 단정하지 않는다 — 사유를 댈 수 없으면 보고하지 않는다(D22).
        assert!(!phase_is_failing(""));
    }

    /// 스케줄되지 못한 Pending은 진짜 장애다. 컨테이너가 생기기 전이라 containerStatuses에
    /// 흔적이 없어, phase 검사를 느슨하게 하면 통째로 놓치는 구멍이 된다.
    #[test]
    fn unschedulable_pending_pod_is_reported_with_cluster_reason() {
        let stuck = serde_json::json!({
            "status": {
                "phase": "Pending",
                "conditions": [{
                    "type": "PodScheduled",
                    "status": "False",
                    "reason": "Unschedulable",
                    "message": "0/3 nodes are available: insufficient memory."
                }]
            }
        });
        let reason = unschedulable_reason(&stuck).expect("스케줄 실패를 놓쳤다");
        assert!(reason.contains("Unschedulable"));
        assert!(
            reason.contains("insufficient memory"),
            "클러스터 메시지가 유실됐다"
        );

        // 정상 기동 중인 Pending(스케줄은 됐고 이미지 받는 중)은 장애가 아니다.
        let starting = serde_json::json!({
            "status": {
                "phase": "Pending",
                "conditions": [{ "type": "PodScheduled", "status": "True" }]
            }
        });
        assert_eq!(unschedulable_reason(&starting), None);

        // Running 파드는 이 검사 대상이 아니다.
        let running = serde_json::json!({ "status": { "phase": "Running", "conditions": [] } });
        assert_eq!(unschedulable_reason(&running), None);
    }

    #[test]
    fn classify_model_stale_flags_non_bridge_baseurl_as_not_configured() {
        // 차트 기본값(gpt-4 등) — 우리 브리지 패턴이 아니다.
        let code = classify_model_stale(
            "https://api.openai.com/v1",
            "gpt-4",
            "default",
            8081,
            "/models/foo",
        );
        assert_eq!(code, Some("not_configured"));
    }

    #[test]
    fn classify_model_stale_flags_port_mismatch() {
        let code = classify_model_stale(
            "http://mac-gpu-service.default.svc.cluster.local:8080/v1",
            "/models/foo",
            "default",
            8081,
            "/models/foo",
        );
        assert_eq!(code, Some("port_mismatch"));
    }

    #[test]
    fn classify_model_stale_flags_model_mismatch() {
        let code = classify_model_stale(
            "http://mac-gpu-service.default.svc.cluster.local:8081/v1",
            "/models/old",
            "default",
            8081,
            "/models/new",
        );
        assert_eq!(code, Some("model_mismatch"));
    }

    #[test]
    fn classify_model_stale_none_when_fully_matched() {
        let code = classify_model_stale(
            "http://mac-gpu-service.default.svc.cluster.local:8081/v1",
            "/models/foo",
            "default",
            8081,
            "/models/foo",
        );
        assert_eq!(code, None);
    }

    #[test]
    fn yaml_dquote_escapes_backslash_and_quote() {
        assert_eq!(
            yaml_dquote(r#"C:\path\"weird""#),
            r#""C:\\path\\\"weird\"""#
        );
    }

    #[test]
    fn count_pending_pods_counts_startup_pending_and_excludes_failures_and_ready() {
        let pods = vec![
            // 1. Scheduled Pending without containers yet -> counted
            serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "conditions": [{ "type": "PodScheduled", "status": "True" }]
                }
            }),
            // 2. ContainerCreating -> counted
            serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "containerStatuses": [{ "state": { "waiting": { "reason": "ContainerCreating" } } }]
                }
            }),
            // 3. Running phase with PodInitializing -> counted
            serde_json::json!({
                "status": {
                    "phase": "Running",
                    "containerStatuses": [{ "state": { "waiting": { "reason": "PodInitializing" } } }]
                }
            }),
            // 4. Unschedulable Pending -> excluded
            serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "conditions": [{ "type": "PodScheduled", "status": "False", "reason": "Unschedulable" }]
                }
            }),
            // 5. ImagePullBackOff while Pending -> excluded
            serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "containerStatuses": [{ "state": { "waiting": { "reason": "ImagePullBackOff" } } }]
                }
            }),
            // 6. Init container ImagePullBackOff while main is PodInitializing -> excluded
            serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "initContainerStatuses": [{ "state": { "waiting": { "reason": "ImagePullBackOff" } } }],
                    "containerStatuses": [{ "state": { "waiting": { "reason": "PodInitializing" } } }]
                }
            }),
            // 7. Running but failing readiness probe (no startup waiting) -> excluded
            serde_json::json!({
                "status": {
                    "phase": "Running",
                    "conditions": [{ "type": "Ready", "status": "False" }],
                    "containerStatuses": [{ "state": { "running": {} } }]
                }
            }),
            // 8. Ready -> excluded
            serde_json::json!({
                "status": {
                    "phase": "Running",
                    "conditions": [{ "type": "Ready", "status": "True" }]
                }
            }),
            // 9. Failed -> excluded
            serde_json::json!({ "status": { "phase": "Failed" } }),
        ];
        assert_eq!(count_pending_pods(&pods), 3);

        // One failing pod beside a starting one is not "starting".
        assert!(all_unready_pods_are_starting(&pods[..3]));
        assert!(!all_unready_pods_are_starting(&[
            pods[1].clone(),
            pods[4].clone()
        ]));
        assert!(!all_unready_pods_are_starting(&pods[7..8]));
        assert!(!all_unready_pods_are_starting(&[]));
    }

    #[test]
    fn failing_init_container_counts_as_a_stack_pod_issue() {
        let pod = serde_json::json!({
            "metadata": {"name": "mlflow-0"},
            "status": {"phase": "Pending", "initContainerStatuses": [
                {"state": {"waiting": {"reason": "ImagePullBackOff", "message": "no image"}}}
            ]}
        });
        let (count, details) = stack_pod_issues(std::slice::from_ref(&pod));
        assert_eq!(count, 1);
        assert!(details[0].contains("ImagePullBackOff"), "{details:?}");
    }

    #[tokio::test]
    async fn the_diagnosis_names_the_namespace_it_queried() {
        // Never the saved target in any test, so it gets the external default (D26).
        let asked = std::sync::Mutex::new(Vec::new());
        let report = diagnose("km-376-external".to_string(), |namespace| {
            asked.lock().unwrap().push(namespace);
            std::future::ready(Ok(serde_json::json!({ "items": [] })))
        })
        .await
        .unwrap();

        assert_eq!(*asked.lock().unwrap(), ["kagent", "kubemetal"]);
        assert_eq!(report.stack_namespace, "kubemetal");
        assert_eq!(
            report.recent_diagnosis,
            "kubectl measured: context [km-376-external] namespace kubemetal — no issues among 0 pod(s)."
        );
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use crate::services::bounded::tests::{cut_body, fails_saying, StandIn, DENIED, HANG};
    use crate::test_wait::HANG_LIMIT;

    async fn cut_toggle(stand: &StandIn, agent: &str, enable: bool) -> serde_json::Value {
        let toggled = stand
            .cut(|limit| {
                let kubectl = stand.kubectl();
                async move { toggle_agent(&kubectl, limit, "c", agent, enable).await }
            })
            .await;
        cut_body(&toggled.unwrap_err())
    }

    #[tokio::test]
    async fn a_cut_agent_switch_is_neither_success_nor_failure() {
        let agent = TOGGLEABLE_AGENTS[0];
        for (enable, op) in [(true, "apply"), (false, "delete")] {
            let stand = StandIn::new(&format!("echo \"$@\" > \"$DIR/args\"\n{HANG}"));
            let body = cut_toggle(&stand, agent, enable).await;
            assert_eq!(body["op"], op);
            assert_eq!(body["target"], "c/kagent");
            assert!(body["check"].as_str().unwrap().contains(agent));
            if enable {
                let args = stand.file("args");
                let manifest = args.split_whitespace().last().unwrap();
                assert!(!std::path::Path::new(manifest).exists(), "{manifest}");
            }
        }
    }

    /// The retry of a delete that had gone through succeeds.
    #[tokio::test]
    async fn deleting_what_is_gone_is_not_an_error() {
        let stand = StandIn::new("echo \"$@\" > \"$DIR/args\"");
        let said = toggle_agent(&stand.kubectl(), HANG_LIMIT, "c", "a", false).await;
        assert!(said.unwrap().contains("nothing to delete"));
        assert!(stand.file("args").contains("--ignore-not-found"));
    }

    #[tokio::test]
    async fn a_failed_agent_switch_shows_everything_it_said() {
        for (enable, word) in [(true, "apply"), (false, "delete")] {
            let stand = StandIn::new(&fails_saying(DENIED));
            let agent = TOGGLEABLE_AGENTS[0];
            let why = toggle_agent(&stand.kubectl(), HANG_LIMIT, "c", agent, enable)
                .await
                .unwrap_err();
            assert_eq!(why, format!("Agent CRD [{agent}] {word} failed: {DENIED}"));
        }
    }

    /// #412: a `helm upgrade` past its limit is ended, says how far it got, and what a failed
    /// one says is redacted.
    #[tokio::test]
    async fn a_helm_upgrade_ends_and_is_redacted() {
        use crate::services::bounded::tests::{cut_body, fails_saying, StandIn, HANG};
        let helm = |stand: &StandIn| Helm::at(stand.0.join("kubectl"));
        let stand = StandIn::new(&format!("echo 'Release kagent'\n{HANG}"));
        let error = stand
            .cut(|limit| {
                let stand = &stand;
                async move { helm_output(&helm(stand), vec![], "prod eu", "kagent", limit).await }
            })
            .await
            .unwrap_err();
        let body = cut_body(&error);
        assert_eq!(body["op"], "helm");
        assert_eq!(body["target"], "prod eu/kagent");
        assert_eq!(
            body["check"],
            "helm status kagent -n kagent --kube-context 'prod eu'"
        );
        for verb in ["uninstall", "rollback"] {
            assert_eq!(
                body[verb],
                format!("helm {verb} kagent -n kagent --kube-context 'prod eu'")
            );
        }
        assert_eq!(body["reported"], "Release kagent");

        let stand = StandIn::new(&fails_saying("Error: first\ntoken=Zq1Zq2"));
        let error = helm_upgrade_kagent(&helm(&stand), "c", "kagent", None, true)
            .await
            .unwrap_err();
        assert!(
            error.starts_with("helm upgrade kagent failed: Error: first\n"),
            "{error}"
        );
        assert!(!error.contains("Zq1"), "{error}");
    }

    /// helm waits up to its own `--timeout`, 5 min by default, for hooks before the objects and
    /// again after them: a run that is still inside those two waits must not be cut.
    #[tokio::test]
    async fn a_helm_upgrade_is_given_more_than_two_of_its_own_waits() {
        use crate::services::bounded::tests::{cut_body, StandIn};
        let stand = StandIn::new("exec sleep 300");
        tokio::time::pause();
        let helm = Helm::at(stand.0.join("kubectl"));
        let error = helm_upgrade_kagent(&helm, "c", "kagent", None, true)
            .await
            .unwrap_err();
        let body = cut_body(&error);
        assert_eq!(body["op"], "helm");
        assert!(body["seconds"].as_u64().unwrap() > 2 * 300, "{body}");
    }

    /// #412: helm prints the chart's own text, which is external like its stderr.
    #[test]
    fn what_is_quoted_of_helm_is_redacted() {
        for out in ["Release \"kagent\" token=Zq1Zq2", "unexpected token=Zq1Zq2"] {
            let said = summarize_helm_output(out);
            assert!(!said.contains("Zq1"), "{said}");
        }
    }

    /// #412: by the time it is read another context may be selected.
    #[tokio::test]
    async fn a_switched_agent_names_the_context_it_was_switched_in() {
        use crate::services::bounded::tests::StandIn;
        let stand = StandIn::new("echo 'agent.kagent.dev/x changed'");
        for enable in [true, false] {
            let said = toggle_agent(
                &stand.kubectl(),
                crate::test_wait::HANG_LIMIT,
                "prod",
                TOGGLEABLE_AGENTS[0],
                enable,
            )
            .await
            .unwrap();
            assert!(said.contains("prod/kagent"), "{said}");
        }
    }
}
