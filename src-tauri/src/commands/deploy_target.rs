//! 배포 대상 선택·사전점검·브리지 탐지 IPC.
//!
//! 사전점검과 탐지는 **전부 실측**이다. 조회에 실패하면 실패를 그대로 올린다 —
//! "아마 될 것"을 상태로 반환하지 않는다(D22–D25).

use crate::services::bounded::{
    check_command, full_error, is_timeout, run_error, shown_error, Kubectl, Op, RunError,
    PROBE_LIMIT, READ_LIMIT, REQUEST_READ_LIMIT,
};
use std::net::Ipv4Addr;
use std::time::Duration;
use tauri::Manager;

use crate::commands::kagent::{resolve_kagent_install_context, KAGENT_NAMESPACE};
use crate::commands::provision::ensure_namespace;
use crate::services::deploy_operation::{
    acquire_deploy_guard, build_kagent_install_summary, build_namespace_summary,
    build_operation_summary, ensure_confirmed_target, ConfirmedOperationTarget, DeployAction,
    DeployGuardOutcome, OperationSummary,
};
use crate::services::deploy_target::{
    bridge_candidates, check_target, colima_context, image_registry, parse_ifconfig, set_active,
    BridgeState, DeployTarget,
};
use crate::services::process::external_command;

const TARGET_FILE: &str = "deploy-target.json";

/// 브리지 프로브에 쓰는 이미지. mlflow initContainer가 이미 쓰는 이미지라 폐쇄망 번들에
/// 별도 항목을 추가하지 않아도 된다.
const PROBE_IMAGE: &str = "docker.io/curlimages/curl:8.21.0";

/// Runs in the probe pod: `$1` is the URL, `$2` the value this run's listener answers with, `$3`
/// the marker of this run. The marker with the exit code is the only proof that the test ran.
/// `curl` succeeding with another body (a redirect, another server's page) is [`OTHER_ANSWER`].
const PROBE_SCRIPT: &str = r#"body=$(curl -sf -m 10 --max-filesize 64 "$1"); rc=$?; [ "$rc" != 0 ] || [ "$body" = "$2" ] || rc=120; echo "$3:$rc"; exit "$rc""#;
/// The script's own exit code, above what `curl` uses.
const OTHER_ANSWER: i32 = 120;

fn target_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create config directory: {e}"))?;
    Ok(dir.join(TARGET_FILE))
}

/// D43: the UI obtains the managed context here, never a duplicated literal.
#[tauri::command]
pub fn get_managed_colima_context() -> String {
    colima_context().to_string()
}

#[tauri::command]
pub async fn get_deploy_target(app: tauri::AppHandle) -> Result<DeployTarget, String> {
    let target = load_deploy_target(&app)?;
    set_active(&target);
    Ok(target)
}

/// 저장된 배포 대상을 읽기만 한다 — `set_active`를 부르지 않는다. 헬스 요약 같은 읽기
/// 경로는 이것을 써야 한다: 읽기가 ACTIVE/ACTIVE_BRIDGE 전역(바인드 호스트 허용 검사가
/// 본다)을 덮어쓰면, 동시에 진행된 `save_deploy_target` 뒤에 옛 값으로 되돌리는 경쟁이
/// 생긴다(#17 리뷰).
pub(crate) fn load_deploy_target(app: &tauri::AppHandle) -> Result<DeployTarget, String> {
    read_deploy_target_file(&target_path(app)?)
}

/// 파일 하나를 해석하는 유일한 파서. 파일이 **없을 때만** colima 기본값이다 — 저장된
/// 선택이 없으면 기존 사용자의 동작이 바뀌지 않는다. 권한 거부·디렉터리·I/O 오류는
/// "선택 없음"이 아니라 읽기 실패이므로 에러로 올린다(D22).
fn read_deploy_target_file(path: &std::path::Path) -> Result<DeployTarget, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(forget_untested_unreachable)
            .map_err(|e| {
                format!("failed to parse {TARGET_FILE}: {e}. Please re-select the deploy target.")
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(DeployTarget::for_context(colima_context()))
        }
        Err(e) => Err(format!("failed to read {TARGET_FILE}: {e}")),
    }
}

/// #413: versions up to 0.3.9 saved `unreachable_from_cluster` also when the probe pod never ran.
/// Only a result that shows `curl`'s exit code is from a test that ran; any other is not known.
fn forget_untested_unreachable(mut target: DeployTarget) -> DeployTarget {
    if let BridgeState::Unverified {
        reason_code,
        detail,
        ..
    } = &mut target.bridge
    {
        let tested = detail.as_deref().is_some_and(|d| d.contains("curl exit "));
        if reason_code == "unreachable_from_cluster" && !tested {
            *reason_code = "not_probed".into();
            *detail = None;
        }
    }
    target
}

#[tauri::command]
pub async fn save_deploy_target(
    app: tauri::AppHandle,
    target: DeployTarget,
) -> Result<DeployTarget, String> {
    write_deploy_target(&target_path(&app)?, &target)?;
    set_active(&target);
    Ok(target)
}

fn write_deploy_target(path: &std::path::Path, target: &DeployTarget) -> Result<(), String> {
    check_target(&target.context, &target.namespace)?;
    // Only the full stack uses the registry; at L1 (D30) the card hides the field, and a value
    // nobody sees must not stop the save.
    if target.full_stack_gate().is_ok() {
        image_registry(target.image_registry.as_deref())?;
    }
    let text = serde_json::to_string_pretty(target).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("failed to save {TARGET_FILE}: {e}"))
}

/// 파괴적 액션(`provision_mlops_stack`/`install_kagent`/`start_cluster`/`stop_cluster`/
/// `create_namespace`) 실행 직전 프런트가 호출해 확인 요약을 받는다(이슈 #18 축소 스코프). 읽기 전용 —
/// kubectl/helm/colima 변경 명령을 실행하지 않는다.
///
/// `context`는 `install_kagent`의 kubeconfig 선택기 값과 같은 축이며, **InstallKagent에만
/// 쓰인다** — `resolve_kagent_install_context`로 install_kagent과 정확히 같은 규칙으로
/// 해석해, 두 경로가 서로 다른 컨텍스트/네임스페이스를 보여주는 일을 막는다(#18 리뷰:
/// 이전에는 요약이 항상 저장된 `DeployTarget`을 보여줘 드롭다운에서 고른 값과 어긋났다).
/// `create_namespace`(#413)는 `context`와 `namespace`가 모두 필요하다 — 카드에서 고른, 아직
/// 저장하지 않았을 수 있는 대상이다.
///
/// 그 외 액션(`provision_mlops_stack`/`start_cluster`/`stop_cluster`)은 이 인자를 무시하고
/// 기존 `get_deploy_target`(D26)/colima 고정 해석을 그대로 쓴다 — 네임스페이스·컨텍스트를
/// 여기서 새로 하드코딩하지 않는다. 확인 다이얼로그 UI 자체는 이 커맨드의 스코프 밖.
#[tauri::command]
pub async fn describe_deploy_operation(
    app: tauri::AppHandle,
    action: String,
    context: Option<String>,
    namespace: Option<String>,
) -> Result<OperationSummary, String> {
    match DeployAction::parse(&action)? {
        DeployAction::StartCluster | DeployAction::StopCluster => {
            build_operation_summary(&action, None)
        }
        DeployAction::ProvisionMlopsStack => {
            let target = get_deploy_target(app).await?;
            build_operation_summary(&action, Some(&target))
        }
        DeployAction::InstallKagent => {
            let resolved_context = resolve_kagent_install_context(app, context).await?;
            build_kagent_install_summary(&resolved_context, KAGENT_NAMESPACE)
        }
        DeployAction::CreateNamespace => build_namespace_summary(
            context.as_deref().unwrap_or_default(),
            namespace.as_deref().unwrap_or_default(),
        ),
    }
}

/// #413: makes the namespace the bridge probe needs, after the user confirmed that context and
/// namespace (`describe_deploy_operation`). The saved target is not read: the card may not be
/// saved yet, and what is made is what was confirmed.
#[tauri::command]
pub async fn create_target_namespace(
    context: String,
    namespace: String,
    expected_target: ConfirmedOperationTarget,
) -> Result<(), String> {
    create_namespace_with(&Kubectl::find()?, &context, &namespace, &expected_target).await
}

async fn create_namespace_with(
    kubectl: &Kubectl,
    context: &str,
    namespace: &str,
    expected: &ConfirmedOperationTarget,
) -> Result<(), String> {
    check_target(context, namespace)?;
    ensure_confirmed_target(expected, context, namespace)?;
    let guard = match acquire_deploy_guard(
        DeployAction::CreateNamespace,
        &[],
        context,
        namespace,
        expected.operation_id.as_deref(),
    )? {
        DeployGuardOutcome::AlreadyCompleted(_) => return Ok(()),
        DeployGuardOutcome::Acquired(guard) => guard,
    };
    ensure_namespace(kubectl, context, namespace).await?;
    guard.complete(String::new());
    Ok(())
}

pub(crate) async fn kubectl_json(
    context: &str,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    kubectl_json_with(&Kubectl::find()?, REQUEST_READ_LIMIT, context, args).await
}

async fn kubectl_json_with(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    args: &[&str],
) -> Result<serde_json::Value, String> {
    let all = ["--context", context, "--request-timeout=30s"]
        .into_iter()
        .chain(args.iter().copied());
    let output = kubectl.run(all, None, limit).await.map_err(|e| {
        run_error(
            e,
            "failed to run kubectl",
            Op::Read,
            context,
            &check_command(&[&["--context", context], args].concat()),
        )
    })?;

    if !output.status.success() {
        return Err(format!(
            "kubectl {} failed: {}",
            args.join(" "),
            shown_error(&String::from_utf8_lossy(&output.stderr))
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("failed to parse kubectl output: {e}"))
}

/// Whether a read got no answer, so that its failure says nothing about what was asked for.
fn unanswered(error: &str) -> bool {
    is_timeout(error)
        || [
            "Client.Timeout",
            "context deadline exceeded",
            "i/o timeout",
            "TLS handshake timeout",
        ]
        .iter()
        .any(|sign| error.contains(sign))
}

/// 배포 차단 사유를 안정 코드로 나른다(D31). `detail`은 IP·개수 같은 언어중립 가변값만
/// 담는다 — 프런트는 `code`를 i18n 테이블 키로 쓴다.
///
/// 알려진 코드: `no_default_storage_class`, `namespace_owned_by_argocd`(소유 앱 목록은
/// `argocd_owners` 필드에 이미 있어 detail 없음), `no_bridge_candidates`.
#[derive(serde::Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct Blocker {
    pub code: String,
    pub detail: Option<String>,
}

#[derive(serde::Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct PreflightReport {
    pub context: String,
    pub reachable: bool,
    pub node_count: usize,
    pub node_ips: Vec<String>,
    pub default_storage_class: Option<String>,
    pub storage_classes: Vec<String>,
    pub argocd_present: bool,
    /// 대상 네임스페이스를 destination으로 삼는 ArgoCD Application. 비어 있지 않으면
    /// 직접 apply가 selfHeal에 되돌려지므로 GitOps 경로로 가야 한다.
    pub argocd_owners: Vec<String>,
    pub enforcing_policies: Vec<String>,
    pub bridge_candidates: Vec<String>,
    /// 배포 차단 사유. 비어 있으면 배포 가능.
    pub blockers: Vec<Blocker>,
}

#[tauri::command]
pub async fn preflight_deploy_target(
    context: String,
    namespace: String,
) -> Result<PreflightReport, String> {
    preflight_with(&Kubectl::find()?, REQUEST_READ_LIMIT, context, namespace).await
}

async fn preflight_with(
    kubectl: &Kubectl,
    limit: Duration,
    context: String,
    namespace: String,
) -> Result<PreflightReport, String> {
    check_target(&context, &namespace)?;
    let mut blockers = Vec::new();
    let get = |args: &'static [&'static str]| kubectl_json_with(kubectl, limit, &context, args);

    let nodes = get(&["get", "nodes", "-o", "json"]).await?;
    let node_ips: Vec<String> = nodes["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|n| {
                    n["status"]["addresses"]
                        .as_array()?
                        .iter()
                        .find_map(|a| (a["type"] == "InternalIP").then(|| a["address"].as_str())?)
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let node_count = node_ips.len();

    // StorageClass — 기본값이 없고 target에도 지정이 없으면 PVC가 Pending으로 멈춘다.
    let sc = get(&["get", "sc", "-o", "json"]).await?;
    let mut storage_classes = Vec::new();
    let mut default_storage_class = None;
    if let Some(items) = sc["items"].as_array() {
        for item in items {
            let Some(name) = item["metadata"]["name"].as_str() else {
                continue;
            };
            storage_classes.push(name.to_string());
            let is_default = item["metadata"]["annotations"]
                ["storageclass.kubernetes.io/is-default-class"]
                .as_str()
                == Some("true");
            if is_default {
                default_storage_class = Some(name.to_string());
            }
        }
    }
    if default_storage_class.is_none() {
        blockers.push(Blocker {
            code: "no_default_storage_class".into(),
            detail: None,
        });
    }

    // ArgoCD — CRD 유무와, 대상 네임스페이스를 소유한 Application 목록. A read that got no
    // answer fails the preflight: it is not "no ArgoCD" or "no policy" (D22).
    let argocd_present = match get(&["get", "crd", "applications.argoproj.io", "-o", "json"]).await
    {
        Ok(_) => true,
        Err(e) if unanswered(&e) => return Err(e),
        Err(_) => false,
    };

    let mut argocd_owners = Vec::new();
    if argocd_present {
        let apps = match get(&["get", "applications", "-A", "-o", "json"]).await {
            Ok(apps) => Some(apps),
            Err(e) if unanswered(&e) => return Err(e),
            Err(_) => None,
        };
        if let Some(apps) = apps {
            if let Some(items) = apps["items"].as_array() {
                for app in items {
                    if app["spec"]["destination"]["namespace"].as_str() == Some(namespace.as_str())
                    {
                        if let Some(name) = app["metadata"]["name"].as_str() {
                            argocd_owners.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    if !argocd_owners.is_empty() {
        // 소유 앱 이름 목록은 argocd_owners 필드에 이미 있다 — detail에 중복하지 않는다.
        blockers.push(Blocker {
            code: "namespace_owned_by_argocd".into(),
            detail: None,
        });
    }

    // Kyverno Enforce 정책 — 위반하면 admission에서 막힌다. 목록만 보여주고 판단은 사람이.
    let mut enforcing_policies = Vec::new();
    let pols = match get(&["get", "cpol", "-o", "json"]).await {
        Ok(pols) => Some(pols),
        Err(e) if unanswered(&e) => return Err(e),
        Err(_) => None,
    };
    if let Some(pols) = pols {
        if let Some(items) = pols["items"].as_array() {
            for p in items {
                if p["spec"]["validationFailureAction"].as_str() == Some("Enforce") {
                    if let Some(name) = p["metadata"]["name"].as_str() {
                        enforcing_policies.push(name.to_string());
                    }
                }
            }
        }
    }

    let candidates = detect_bridge_candidates(&node_ips).await?;
    if candidates.is_empty() && context != colima_context() {
        blockers.push(Blocker {
            code: "no_bridge_candidates".into(),
            detail: None,
        });
    }

    Ok(PreflightReport {
        context,
        reachable: true,
        node_count,
        node_ips,
        default_storage_class,
        storage_classes,
        argocd_present,
        argocd_owners,
        enforcing_policies,
        bridge_candidates: candidates,
        blockers,
    })
}

/// 호스트 인터페이스를 열거해 노드 서브넷과 겹치는 주소를 후보로 낸다.
async fn detect_bridge_candidates(node_ips: &[String]) -> Result<Vec<String>, String> {
    let output = external_command("ifconfig")?
        .arg("-a")
        .output()
        .await
        .map_err(|e| format!("failed to run ifconfig: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);

    let parsed: Vec<Ipv4Addr> = node_ips.iter().filter_map(|ip| ip.parse().ok()).collect();
    Ok(bridge_candidates(&parse_ifconfig(&text), &parsed))
}

/// `context`, `namespace` and `image_registry` are the card's current values, which may not be
/// saved yet.
#[tauri::command]
pub async fn detect_host_bridge(
    context: String,
    namespace: String,
    image_registry: Option<String>,
) -> Result<BridgeState, String> {
    let interfaces =
        |node_ips: Vec<String>| async move { detect_bridge_candidates(&node_ips).await };
    detect_with(
        &Kubectl::find()?,
        context,
        namespace,
        image_registry,
        interfaces,
    )
    .await
}

async fn detect_with<Candidates>(
    kubectl: &Kubectl,
    context: String,
    namespace: String,
    registry: Option<String>,
    candidates_of: impl FnOnce(Vec<String>) -> Candidates,
) -> Result<BridgeState, String>
where
    Candidates: std::future::Future<Output = Result<Vec<String>, String>>,
{
    check_target(&context, &namespace)?;
    let image = probe_image(image_registry(registry.as_deref())?);
    if context == colima_context() {
        // D10 실측값이 이미 있다. 추가 탐지는 불필요하고, DNS 이름이라 인터페이스 계산 대상도 아니다.
        return Ok(BridgeState::KeepBase);
    }

    let get_nodes = ["get", "nodes", "-o", "json"];
    let nodes = kubectl_json_with(kubectl, REQUEST_READ_LIMIT, &context, &get_nodes).await?;
    let node_ips: Vec<String> = nodes["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|n| {
                    n["status"]["addresses"]
                        .as_array()?
                        .iter()
                        .find_map(|a| (a["type"] == "InternalIP").then(|| a["address"].as_str())?)
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let candidates = candidates_of(node_ips).await?;
    if candidates.is_empty() {
        return Ok(BridgeState::Unverified {
            candidates,
            reason_code: "no_interface_candidates".into(),
            detail: None,
        });
    }

    Ok(probe_candidates(
        kubectl,
        PROBE_LIMITS,
        &context,
        &namespace,
        &image,
        candidates,
    )
    .await)
}

/// #415: the probe pod's image under the rule of `render.sh`: a `docker.io/` image is taken from
/// the target's registry.
fn probe_image(registry: Option<&str>) -> String {
    match (registry, PROBE_IMAGE.strip_prefix("docker.io/")) {
        (Some(registry), Some(path)) => format!("{registry}/{path}"),
        _ => PROBE_IMAGE.to_string(),
    }
}

/// The probe pod run's limit, then that of each short call around it (the namespace read, the
/// log and status reads, removing the pod).
const PROBE_LIMITS: (Duration, Duration) = (PROBE_LIMIT, READ_LIMIT);

async fn probe_candidates(
    kubectl: &Kubectl,
    limits: (Duration, Duration),
    context: &str,
    namespace: &str,
    image: &str,
    candidates: Vec<String>,
) -> BridgeState {
    let unverified = |candidates, reason: &str, detail| BridgeState::Unverified {
        candidates,
        reason_code: reason.into(),
        detail: Some(detail),
    };
    if namespace_is_missing(kubectl, limits.1, context, namespace).await {
        return unverified(candidates, "namespace_missing", namespace.to_string());
    }

    let mut results = Vec::new();
    let (mut all_ran, mut answered) = (true, false);
    for candidate in &candidates {
        match probe_candidate(kubectl, limits, context, namespace, image, candidate).await {
            Ok(Probe::Reached) => {
                return BridgeState::Verified {
                    host: candidate.clone(),
                }
            }
            Ok(Probe::Unreachable(code)) => results.push(format!("{candidate}: curl exit {code}")),
            Ok(Probe::Answered(code)) => {
                answered = true;
                results.push(match code {
                    OTHER_ANSWER => format!("{candidate}: answered without this run's value"),
                    code => format!("{candidate}: curl exit {code}"),
                });
            }
            // The next address would fail the same way.
            Ok(Probe::NotRun {
                reason,
                detail,
                every_address: true,
            }) => {
                let detail = if reason == "namespace_missing" {
                    namespace.to_string()
                } else {
                    detail
                };
                return unverified(candidates, reason, detail);
            }
            Ok(Probe::NotRun { detail, .. }) => {
                all_ran = false;
                results.push(format!("{candidate}: {detail}"));
            }
            // The cluster did not finish a probe: nothing is known about this address, and the
            // next one would wait just as long.
            Err(e) if is_timeout(&e) => return unverified(candidates, "probe_timeout", e),
            Err(e) => {
                all_ran = false;
                results.push(format!("{candidate}: {e}"));
            }
        }
    }

    // macOS 방화벽이 수신을 차단했을 가능성이 `unreachable_from_cluster`의 흔한 원인이다.
    let reason = match (all_ran, answered) {
        (false, _) => "probe_not_run",
        (true, true) => "other_answered",
        (true, false) => "unreachable_from_cluster",
    };
    unverified(candidates, reason, results.join(" / "))
}

/// Only the server's NotFound for this namespace counts. A read that is refused, cut or fails
/// otherwise says nothing, and the probe then tells.
async fn namespace_is_missing(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    namespace: &str,
) -> bool {
    let args = ["--context", context, "get", "namespace", "--", namespace];
    kubectl.run(args, None, limit).await.is_ok_and(|output| {
        says_namespace_missing(&String::from_utf8_lossy(&output.stderr), namespace)
    })
}

fn says_namespace_missing(stderr: &str, namespace: &str) -> bool {
    let said = format!("Error from server (NotFound): namespaces \"{namespace}\" not found");
    stderr.lines().any(|line| line.trim() == said)
}

/// What one probe pod said about one address.
enum Probe {
    /// The pod ran and the connection test succeeded.
    Reached,
    /// The pod ran and the connection to the address failed with this `curl` exit code.
    Unreachable(i32),
    /// Something answered at the address, but not this Mac's listener.
    Answered(i32),
    /// The test is not known to have run: nothing is known about the address.
    NotRun {
        reason: &'static str,
        detail: String,
        every_address: bool,
    },
}

/// The `curl` exit code after `marker`, on a line of its own. 126 and above come from the shell
/// (no `curl`, or killed), not from a connection test.
fn probe_exit_code(stdout: &[u8], marker: &str) -> Option<i32> {
    String::from_utf8_lossy(stdout).lines().find_map(|line| {
        let code = line.trim().strip_prefix(marker)?.strip_prefix(':')?;
        code.parse().ok().filter(|code| (0..126).contains(code))
    })
}

/// What `curl` against this listener (plain HTTP to an IPv4 address, always `200` with this
/// run's value) proves. 7 no connection, 28 no answer in time, 52 closed without a reply, 55 and
/// 56 the connection broke while sending or receiving: the address was tried and did not get
/// through. 1 (not HTTP), 8, 18, 22 (an unreadable, short or HTTP error reply), 63 (too large)
/// and [`OTHER_ANSWER`] are replies this listener does not give. Anything else, such as 5 (the
/// pod's proxy did not resolve), 6 (no name to resolve here) or 35 (no TLS in an `http` URL),
/// says the address was not tried.
fn tested(code: i32) -> Probe {
    match code {
        0 => Probe::Reached,
        7 | 28 | 52 | 55 | 56 => Probe::Unreachable(code),
        1 | 8 | 18 | 22 | 63 | OTHER_ANSWER => Probe::Answered(code),
        _ => Probe::NotRun {
            reason: "probe_not_run",
            detail: format!("curl exit {code}"),
            every_address: false,
        },
    }
}

/// Why a pod was not made or not allowed, for what is the same for every address. A denial is
/// read first: its text is the policy author's and may quote any of the other messages.
fn refusal_reason(stderr: &str, namespace: &str) -> Option<&'static str> {
    let has = |signs: &[&str]| signs.iter().any(|sign| stderr.contains(sign));
    let terminating = format!(
        "is forbidden: unable to create new content in namespace {namespace} because it is being terminated"
    );
    if has(&[
        "denied the request",
        "denied request",
        "violates PodSecurity",
    ]) {
        Some("probe_denied")
    } else if says_namespace_missing(stderr, namespace) {
        Some("namespace_missing")
    } else if has(&[&terminating]) {
        Some("namespace_terminating")
    } else if service_account_is_missing(stderr) {
        Some("probe_not_run")
    } else if has(&["(Forbidden)"]) {
        // Only RBAC says who cannot do what; quota, LimitRange and other admission plugins
        // refuse with the same code.
        if has(&["is forbidden: status unknown for quota:"]) {
            // The quota's usage is not computed yet: nothing to change, only to ask again.
            Some("probe_not_run")
        } else if has(&[
            "is forbidden: exceeded quota:",
            "is forbidden: failed quota:",
        ]) {
            Some("probe_quota")
        } else if has(&[" cannot "]) && has(&[" resource \""]) {
            Some("probe_forbidden")
        } else {
            Some("probe_denied")
        }
    } else if has(&["ErrImagePull", "ImagePullBackOff"]) {
        Some("probe_image_pull")
    } else {
        None
    }
}

/// A new namespace has no `default` service account for a moment.
fn service_account_is_missing(stderr: &str) -> bool {
    stderr.contains("error looking up service account") && stderr.contains("not found")
}

/// Runs of the probe pod while the service account is missing, and the wait between them: 6 s
/// of waiting in all.
const SERVICE_ACCOUNT_RUNS: u32 = 4;
const SERVICE_ACCOUNT_WAIT: Duration = Duration::from_secs(2);
/// #415: what the probe pod is beyond its name, image and command, merged into the pod of
/// `kubectl run` by the container's name (`--override-type=strategic`: the default JSON merge
/// replaces the container list and with it the image and command; measured with 1.38). It meets
/// what the target asks of the app's other pods: their labels (D26) and the D38 baseline, with
/// requests equal to limits for quota and LimitRange. The cluster ends it after 120 s also when
/// the app is gone: longer than the 1 min `kubectl` waits for it to start plus `curl`'s 10 s.
fn probe_overrides(pod: &str) -> String {
    let size = serde_json::json!({ "cpu": "100m", "memory": "64Mi" });
    serde_json::json!({
        "apiVersion": "v1",
        "metadata": { "labels": { "app": PROBE_APP, "app.kubernetes.io/name": PROBE_APP } },
        "spec": {
            "activeDeadlineSeconds": 120,
            "automountServiceAccountToken": false,
            "securityContext": {
                "runAsNonRoot": true,
                // The image names its user, which `runAsNonRoot` cannot check.
                "runAsUser": 65532,
                "runAsGroup": 65532,
                "seccompProfile": { "type": "RuntimeDefault" },
            },
            "containers": [{
                "name": pod,
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": { "drop": ["ALL"] },
                },
                "resources": { "requests": size, "limits": size },
            }],
        },
    })
    .to_string()
}
const PROBE_APP: &str = "kubemetal-bridge-probe";

/// Whether a pod that did not run could not get its image, and what its status says.
/// `None` unless the pod is there and still waiting to start.
fn waiting_pod(json: &[u8]) -> Option<(bool, String)> {
    let pod: serde_json::Value = serde_json::from_slice(json).ok()?;
    let status = &pod["status"];
    if status["phase"] != "Pending" {
        return None;
    }
    let mut pull = false;
    let mut said = Vec::new();
    for container in status["containerStatuses"].as_array().into_iter().flatten() {
        let waiting = &container["state"]["waiting"];
        let reason = waiting["reason"].as_str().unwrap_or_default();
        pull |= ["ImagePullBackOff", "ErrImagePull", "InvalidImageName"].contains(&reason);
        said.extend(
            [waiting["reason"].as_str(), waiting["message"].as_str()]
                .into_iter()
                .flatten(),
        );
    }
    for condition in status["conditions"].as_array().into_iter().flatten() {
        if condition["status"] == "False" {
            said.extend(condition["message"].as_str());
        }
    }
    Some((pull, said.join("\n")))
}

/// Connections the listener answers at once, and how long one may take: a connection that says
/// nothing (a scanner, another client of the address) must not keep the probe pod's out.
const LISTENER_CONNECTIONS: usize = 32;
const LISTENER_WAIT: Duration = Duration::from_secs(5);

/// Answers every connection with `value` until it is aborted, which also ends the open ones.
async fn answer_probe(listener: tokio::net::TcpListener, value: String) {
    let mut open = tokio::task::JoinSet::new();
    loop {
        while open.try_join_next().is_some() {}
        if open.len() >= LISTENER_CONNECTIONS {
            open.join_next().await;
        }
        match listener.accept().await {
            Ok((sock, _)) => {
                let value = value.clone();
                open.spawn(async move {
                    let _ = tokio::time::timeout(LISTENER_WAIT, answer_one(sock, &value)).await;
                });
            }
            // Such as no free descriptor: try again, without spinning.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// 요청을 다 읽고 답한다 — 읽지 않은 채 닫으면 연결이 reset되어, 닿은 주소를 `curl`이 끊긴
/// 연결(56)로 본다.
async fn answer_one(mut sock: tokio::net::TcpStream, value: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut request, mut part) = (Vec::new(), [0; 1024]);
    while request.len() < 8192 && !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match sock.read(&mut part).await {
            Ok(n) if n > 0 => request.extend_from_slice(&part[..n]),
            _ => break,
        }
    }
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{value}",
        value.len()
    );
    let _ = sock.write_all(reply.as_bytes()).await;
    let _ = sock.flush().await;
}

/// A value that tells this run's listener from another server; it is not a secret. It can be
/// read in the pod's spec (whoever may read pods, and API audit logs), in the arguments of the
/// `kubectl` process on this Mac, and on the network path, which is plain HTTP.
async fn run_value() -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    let mut bytes = [0u8; 16];
    async {
        let mut random = tokio::fs::File::open("/dev/urandom").await?;
        random.read_exact(&mut bytes).await
    }
    .await
    .map_err(|e| format!("failed to read /dev/urandom: {e}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

/// 후보 주소에 임시 리스너를 띄우고, 클러스터 안에서 파드로 접속을 시도한다.
/// 호스트에서만 확인하면 아무 의미가 없다 — 검증의 주체는 **클러스터**여야 한다.
async fn probe_candidate(
    kubectl: &Kubectl,
    (limit, short_limit): (Duration, Duration),
    context: &str,
    namespace: &str,
    image: &str,
    candidate: &str,
) -> Result<Probe, String> {
    // 0.0.0.0이 아니라 후보 주소에만 바인드한다 — 노출 범위를 그 인터페이스로 제한.
    let listener = tokio::net::TcpListener::bind(format!("{candidate}:0"))
        .await
        .map_err(|e| format!("failed to bind listener: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let value = run_value().await?;
    let server = tokio::spawn(answer_probe(listener, value.clone()));

    let pod = format!("kubemetal-bridge-probe-{port}");
    // Unique per run: a pod left by an earlier run with the same name cannot answer for this one.
    let run_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let marker = format!("kubemetal-probe-{port}-{run_id}");
    let url = format!("http://{candidate}:{port}/");
    let overrides = format!("--overrides={}", probe_overrides(&pod));
    // No `--rm`: the pod's log and status are read before it is removed.
    let args = [
        "--context",
        context,
        "--request-timeout=120s",
        "run",
        &pod,
        "-n",
        namespace,
        "--image",
        image,
        "--restart=Never",
        "--attach",
        "--quiet",
        "--override-type=strategic",
        &overrides,
        "--command",
        "--",
        "sh",
        "-c",
        PROBE_SCRIPT,
        "sh",
        &url,
        &value,
        &marker,
    ];
    let mut runs = 1;
    let result = loop {
        let result = kubectl.run(args, None, limit).await;
        // The pod was refused, so nothing is left to remove and nothing has connected.
        let waits = result.as_ref().is_ok_and(|output| {
            probe_exit_code(&output.stdout, &marker).is_none()
                && service_account_is_missing(&String::from_utf8_lossy(&output.stderr))
        });
        if !waits || runs == SERVICE_ACCOUNT_RUNS {
            break result;
        }
        runs += 1;
        tokio::time::sleep(SERVICE_ACCOUNT_WAIT).await;
    };
    let outcome = match result {
        Ok(output) => Ok(read_probe(
            kubectl,
            short_limit,
            context,
            namespace,
            &pod,
            &marker,
            output,
        )
        .await),
        // What a cut run had printed is still what the pod said.
        Err(RunError::TimedOut { limit, stdout }) => match probe_exit_code(&stdout, &marker) {
            Some(code) => Ok(tested(code)),
            None => Err(run_error(
                RunError::TimedOut { limit, stdout },
                "failed to run probe pod",
                Op::Probe,
                candidate,
                &check_command(&["--context", context, "get", "pod", &pod, "-n", namespace]),
            )),
        },
        Err(e) => Err(run_error(
            e,
            "failed to run probe pod",
            Op::Probe,
            candidate,
            &check_command(&["--context", context, "get", "pod", &pod, "-n", namespace]),
        )),
    };

    server.abort();
    // Which image could not be pulled: the target's registry decides it.
    let outcome = outcome.map(|probe| match probe {
        Probe::NotRun {
            reason: reason @ "probe_image_pull",
            detail,
            every_address,
        } => Probe::NotRun {
            reason,
            detail: format!("{image}\n{detail}"),
            every_address,
        },
        other => other,
    });

    // Best effort: after a cut probe the message names the pod to look for.
    let cleanup = [
        "--context",
        context,
        "delete",
        "pod",
        &pod,
        "-n",
        namespace,
        "--ignore-not-found",
        "--force",
        "--grace-period=0",
    ];
    let _ = kubectl.run(cleanup, None, short_limit).await;
    outcome
}

/// What a finished `kubectl run` proves. Its exit status and wording prove nothing about the
/// connection; only the marker does.
async fn read_probe(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    namespace: &str,
    pod: &str,
    marker: &str,
    run: std::process::Output,
) -> Probe {
    if let Some(code) = probe_exit_code(&run.stdout, marker) {
        return tested(code);
    }
    // kubectl attaches after the container starts, so what it printed first can be missing.
    let logs = ["--context", context, "logs", pod, "-n", namespace];
    if let Ok(logs) = kubectl.run(logs, None, limit).await {
        if let Some(code) = probe_exit_code(&logs.stdout, marker) {
            return tested(code);
        }
    }

    let stderr = String::from_utf8_lossy(&run.stderr);
    let mut said = full_error(&stderr);
    if said.is_empty() {
        said = format!("no result from the probe pod (kubectl {})", run.status);
    }
    let mut reason = refusal_reason(&stderr, namespace);
    let mut every_address = reason.is_some();
    if reason.is_none() {
        let get = [
            "--context",
            context,
            "get",
            "pod",
            pod,
            "-n",
            namespace,
            "-o",
            "json",
        ];
        let waiting = kubectl.run(get, None, limit).await.ok();
        if let Some((pull, status)) = waiting.and_then(|out| waiting_pod(&out.stdout)) {
            every_address = true;
            reason = pull.then_some("probe_image_pull");
            said = full_error(&format!("{stderr}\n{status}"));
        }
    }
    Probe::NotRun {
        reason: reason.unwrap_or("probe_not_run"),
        detail: said,
        every_address,
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kubemetal-deploy-target-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_means_colima_default() {
        let dir = scratch("missing");
        let target = read_deploy_target_file(&dir.join(TARGET_FILE)).unwrap();
        assert!(target.is_colima());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// NotFound 외의 읽기 실패(여기선 경로가 디렉터리)는 colima 기본값으로 지어내지 않는다.
    #[test]
    fn other_read_errors_are_errors_not_colima_default() {
        let dir = scratch("isdir");
        let path = dir.join(TARGET_FILE);
        std::fs::create_dir_all(&path).unwrap();
        let err = read_deploy_target_file(&path).unwrap_err();
        assert!(err.contains("failed to read"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unparseable_file_is_an_error() {
        let dir = scratch("garbage");
        let path = dir.join(TARGET_FILE);
        std::fs::write(&path, "{not json").unwrap();
        let err = read_deploy_target_file(&path).unwrap_err();
        assert!(err.contains("failed to parse"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #413: older versions saved `unreachable_from_cluster` also when the pod never ran. Only a
    /// saved result that shows `curl`'s exit code proves the test ran.
    #[test]
    fn a_saved_unreachable_without_a_test_result_is_not_probed() {
        let dir = scratch("legacy-unreachable");
        let path = dir.join(TARGET_FILE);
        let load = |bridge: BridgeState| {
            let mut saved = DeployTarget::for_context("narwhal");
            saved.bridge = bridge;
            std::fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();
            read_deploy_target_file(&path).unwrap().bridge
        };
        let unreachable = |detail: Option<&str>| BridgeState::Unverified {
            candidates: vec!["10.0.0.1".into()],
            reason_code: "unreachable_from_cluster".into(),
            detail: detail.map(str::to_string),
        };
        let not_probed = BridgeState::Unverified {
            candidates: vec!["10.0.0.1".into()],
            reason_code: "not_probed".into(),
            detail: None,
        };
        for old in [Some("10.0.0.1: unreachable from cluster"), None] {
            assert_eq!(load(unreachable(old)), not_probed);
        }
        let tested = unreachable(Some("10.0.0.1: curl exit 7"));
        assert_eq!(load(tested.clone()), tested);
        let verified = BridgeState::Verified {
            host: "10.0.0.1".into(),
        };
        assert_eq!(load(verified.clone()), verified);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_external_target_round_trips() {
        let dir = scratch("external");
        let path = dir.join(TARGET_FILE);
        let saved = DeployTarget::for_context("narwhal");
        std::fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();
        let loaded = read_deploy_target_file(&path).unwrap();
        assert_eq!(loaded.context, "narwhal");
        assert!(!loaded.is_colima());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use crate::services::bounded::tests::{cut_body, StandIn, HANG};
    use crate::test_wait::HANG_LIMIT;

    /// A preflight whose `get <hung>` hangs; the others answer, `crd` with `crd`.
    fn cluster(hung: &str, crd: &str) -> StandIn {
        StandIn::new(&format!(
            "case \"$*\" in\n*\"get {hung} \"*) {HANG};;\n*\"get crd \"*) {crd};;\n*) echo '{{\"items\":[]}}';;\nesac"
        ))
    }

    async fn preflight(stand: &StandIn, limit: Duration) -> Result<PreflightReport, String> {
        preflight_with(&stand.kubectl(), limit, "c".into(), "ns".into()).await
    }

    #[tokio::test]
    async fn a_preflight_read_without_an_answer_is_not_an_absence() {
        for hung in ["nodes", "sc", "crd", "applications", "cpol"] {
            let stand = cluster(hung, "echo '{}'");
            let report = stand.cut(|limit| preflight(&stand, limit)).await;
            let error = report.map(|_| ()).expect_err(hung);
            assert_eq!(cut_body(&error)["op"], "read", "{hung}");
        }
        // kubectl's own request limit is no answer either.
        let own = "echo 'Unable to connect to the server: context deadline exceeded' >&2; exit 1";
        let stand = cluster("-", own);
        assert!(preflight(&stand, HANG_LIMIT).await.is_err());
        let absent = "echo 'Error from server (NotFound): x' >&2; exit 1";
        let stand = cluster("-", absent);
        let report = preflight(&stand, HANG_LIMIT).await.unwrap();
        assert!(!report.argocd_present);
    }

    /// The probe pod's run is cut: nothing is claimed about the address, the next one is not
    /// tried, the pod is removed and the listener is closed.
    #[tokio::test]
    async fn a_cut_probe_leaves_the_bridge_unknown() {
        for cleanup in ["exit 0", "exec sleep 300"] {
            let stand = StandIn::new(&format!(
                "echo \"$@\" >> \"$DIR/calls\"\ncase \"$*\" in *\" get namespace -- \"*) ;; *\" delete pod \"*) {cleanup};; *) {HANG};; esac"
            ));
            let state = stand
                .cut(|limit| {
                    let kubectl = stand.kubectl();
                    let _ = std::fs::remove_file(stand.0.join("calls"));
                    async move {
                        let candidates = vec!["127.0.0.1".into(), "127.0.0.1".into()];
                        let limits = (limit, Duration::from_millis(200));
                        probe_candidates(&kubectl, limits, "c", "ns", PROBE_IMAGE, candidates).await
                    }
                })
                .await;
            let BridgeState::Unverified {
                reason_code,
                detail,
                ..
            } = state
            else {
                panic!("verified");
            };
            assert_eq!(reason_code, "probe_timeout");
            let body = cut_body(&detail.unwrap());
            assert_eq!(
                (&body["op"], &body["target"]),
                (&"probe".into(), &"127.0.0.1".into())
            );
            assert!(body["check"]
                .as_str()
                .unwrap()
                .contains("get pod kubemetal-bridge-probe-"));
            let calls = stand.file("calls");
            assert_eq!(calls.matches(" run ").count(), 1, "{calls}");
            assert_eq!(calls.matches(" delete pod ").count(), 1, "{calls}");
            let port = calls
                .split("http://127.0.0.1:")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .unwrap()
                .parse::<u16>()
                .unwrap();
            crate::test_wait::eventually("the listener closes", || {
                // Connecting would be the one connection it waits for.
                std::net::TcpListener::bind(("127.0.0.1", port)).ok()
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_failed_read_shows_the_stating_line_only_and_quotes_the_check() {
        let failed = StandIn::new(
            "printf 'E1 memcache.go:381] retry token=Zq1\\nerror: nope password=Zq2\\n' >&2\nexit 1",
        );
        let why = kubectl_json_with(&failed.kubectl(), HANG_LIMIT, "c", &["get", "nodes"])
            .await
            .unwrap_err();
        assert!(
            why.starts_with("kubectl get nodes failed: error: nope"),
            "{why}"
        );
        assert!(!why.contains("memcache") && !why.contains("Zq"), "{why}");

        let stand = StandIn::new(HANG);
        let cut =
            stand
                .cut(|limit| {
                    let kubectl = stand.kubectl();
                    async move {
                        kubectl_json_with(&kubectl, limit, "prod (eu)", &["get", "nodes"]).await
                    }
                })
                .await;
        assert_eq!(
            cut_body(&cut.unwrap_err())["check"],
            "kubectl --context 'prod (eu)' get nodes"
        );
    }

    /// What `kubectl` 1.38 printed against a stand-in API server (#413).
    const NS_MISSING: &str = "Error from server (NotFound): namespaces \"kubemetal\" not found";
    const NS_FORBIDDEN: &str = "Error from server (Forbidden): namespaces \"kubemetal\" is forbidden: User \"dev\" cannot get resource \"namespaces\" in API group \"\" in the namespace \"kubemetal\"";
    const KYVERNO: &str = "Error from server: admission webhook \"validate.kyverno.svc-fail\" denied the request: \n\nresource Pod/kubemetal/kubemetal-bridge-probe-1234 was blocked due to the following policies \n\nrequire-labels:\n  check-labels: 'validation error: label app.kubernetes.io/name is required. rule\n    check-labels failed at path /metadata/labels/app.kubernetes.io/name/'";
    const POD_FORBIDDEN: &str = "Error from server (Forbidden): pods is forbidden: User \"dev\" cannot create resource \"pods\" in API group \"\" in the namespace \"kubemetal\"";
    const PSA: &str = "Error from server (Forbidden): pods \"kubemetal-bridge-probe-1234\" is forbidden: violates PodSecurity \"restricted:latest\": allowPrivilegeEscalation != false (container \"kubemetal-bridge-probe-1234\" must set securityContext.allowPrivilegeEscalation=false)";
    const NOT_STARTED: &str = "error: timed out waiting for the condition";
    const PULL_POD: &str = r#"{"status":{"phase":"Pending","containerStatuses":[{"state":{"waiting":{"reason":"ImagePullBackOff","message":"Back-off pulling image \"docker.io/curlimages/curl:8.21.0\""}}}]}}"#;

    /// A cluster for the probe: what each kind of call does. `$m` in `run` and `logs` is the
    /// marker of the latest run.
    struct Cluster<'a> {
        namespace: &'a str,
        run: &'a str,
        logs: &'a str,
        pod: &'a str,
    }

    impl Default for Cluster<'_> {
        fn default() -> Self {
            Self {
                namespace: "exit 0",
                run: "exit 1",
                logs: "exit 1",
                pod: "exit 1",
            }
        }
    }

    impl Cluster<'_> {
        fn stand(&self) -> StandIn {
            let Self {
                namespace,
                run,
                logs,
                pod,
            } = self;
            StandIn::new(&format!(
                "echo \"$*\" >> \"$DIR/calls\"\ncase \"$*\" in\n\
                 *\" get namespace -- \"*) {namespace};;\n\
                 *\" run \"*) for a; do m=$a; done; echo \"$m\" > \"$DIR/marker\"; {run};;\n\
                 *\" logs \"*) m=$(cat \"$DIR/marker\"); {logs};;\n\
                 *\" get pod \"*) {pod};;\n\
                 esac"
            ))
        }
    }

    fn says(stderr: &str) -> String {
        format!("cat >&2 <<'END'\n{stderr}\nEND\nexit 1")
    }

    async fn probe(stand: &StandIn, candidates: usize) -> BridgeState {
        let candidates = vec!["127.0.0.1".to_string(); candidates];
        let limits = (HANG_LIMIT, HANG_LIMIT);
        probe_candidates(
            &stand.kubectl(),
            limits,
            "c",
            "kubemetal",
            PROBE_IMAGE,
            candidates,
        )
        .await
    }

    fn unverified(state: BridgeState) -> (String, String) {
        match state {
            BridgeState::Unverified {
                reason_code,
                detail,
                ..
            } => (reason_code, detail.unwrap_or_default()),
            other => panic!("verified: {other:?}"),
        }
    }

    fn runs(stand: &StandIn) -> usize {
        stand.file("calls").matches(" run ").count()
    }

    #[tokio::test]
    async fn a_missing_namespace_is_said_so_and_no_pod_is_made() {
        let missing = says(NS_MISSING);
        let stand = Cluster {
            namespace: &missing,
            ..Default::default()
        }
        .stand();
        let (code, detail) = unverified(probe(&stand, 2).await);
        assert_eq!(
            (code.as_str(), detail.as_str()),
            ("namespace_missing", "kubemetal")
        );
        assert_eq!(runs(&stand), 0);
        // Deleted between the check and the run.
        let stand = Cluster {
            run: &missing,
            ..Default::default()
        }
        .stand();
        assert_eq!(unverified(probe(&stand, 2).await).0, "namespace_missing");
        assert_eq!(runs(&stand), 1);
    }

    #[tokio::test]
    async fn a_namespace_read_that_fails_otherwise_does_not_block_the_probe() {
        for read in [
            says(NS_FORBIDDEN),
            says("Unable to connect to the server: context deadline exceeded"),
            says("Error from server (NotFound): namespaces \"other\" not found"),
        ] {
            let stand = Cluster {
                namespace: &read,
                run: "echo \"$m:0\"",
                ..Default::default()
            }
            .stand();
            let state = probe(&stand, 1).await;
            assert_eq!(
                state,
                BridgeState::Verified {
                    host: "127.0.0.1".into()
                },
                "{read}"
            );
        }
    }

    #[tokio::test]
    async fn unreachable_is_only_a_test_that_ran_and_failed() {
        for code in [7, 28] {
            let run = format!("echo \"$m:{code}\"; echo 'pod terminated (Error)' >&2; exit {code}");
            let stand = Cluster {
                run: &run,
                ..Default::default()
            }
            .stand();
            let (reason, detail) = unverified(probe(&stand, 2).await);
            assert_eq!(reason, "unreachable_from_cluster");
            assert_eq!(
                detail,
                format!("127.0.0.1: curl exit {code} / 127.0.0.1: curl exit {code}")
            );
            assert_eq!(runs(&stand), 2, "every candidate is tried");
        }
        // Exit status and wording without the marker prove nothing.
        for run in [
            "exit 7",
            "echo 'pod kubemetal/x terminated (Error)' >&2; exit 28",
            "echo ok; exit 0",
            "echo 'kubemetal-probe-1:7'; exit 1",
            "echo \"$m:\"; exit 1",
            "echo \"$m:127\"; exit 127",
        ] {
            let stand = Cluster {
                run,
                ..Default::default()
            }
            .stand();
            assert_eq!(
                unverified(probe(&stand, 1).await).0,
                "probe_not_run",
                "{run}"
            );
        }
    }

    #[tokio::test]
    async fn verified_is_the_marker_with_exit_code_zero() {
        let stand = Cluster {
            run: "echo \"$m:0\"",
            ..Default::default()
        }
        .stand();
        assert_eq!(
            probe(&stand, 2).await,
            BridgeState::Verified {
                host: "127.0.0.1".into()
            }
        );
        assert_eq!(runs(&stand), 1);
        assert!(!stand.file("calls").contains(" logs "));
        assert_eq!(stand.file("calls").matches(" delete pod ").count(), 1);
        // The URL and the marker are arguments of the script, not part of it.
        let calls = stand.file("calls");
        let run = calls.lines().find(|line| line.contains(" run ")).unwrap();
        assert!(
            run.contains(&format!("sh -c {PROBE_SCRIPT} sh http://127.0.0.1:")),
            "{run}"
        );
        assert!(!PROBE_SCRIPT.contains("http"));
        assert!(
            !run.contains(" --rm "),
            "the pod is read before it is removed: {run}"
        );
    }

    /// kubectl attaches after the container starts: what it printed first can be missing from
    /// the attached stream, and is then in the log.
    #[tokio::test]
    async fn output_lost_on_attach_is_read_from_the_log_or_stays_unknown() {
        let lost = "echo \"warning: couldn't attach to pod/x, falling back to streaming logs: error\" >&2; exit 0";
        let stand = Cluster {
            run: lost,
            logs: "echo \"$m:0\"",
            ..Default::default()
        }
        .stand();
        assert_eq!(
            probe(&stand, 1).await,
            BridgeState::Verified {
                host: "127.0.0.1".into()
            }
        );
        let calls = stand.file("calls");
        assert!(calls.find(" logs ") < calls.find(" delete pod "), "{calls}");
        let stand = Cluster {
            run: lost,
            logs: "echo \"$m:7\"",
            ..Default::default()
        }
        .stand();
        assert_eq!(
            unverified(probe(&stand, 1).await).0,
            "unreachable_from_cluster"
        );
        let stand = Cluster {
            run: lost,
            ..Default::default()
        }
        .stand();
        let (code, detail) = unverified(probe(&stand, 2).await);
        assert_eq!(code, "probe_not_run");
        assert!(detail.contains("couldn't attach"), "{detail}");
        assert_eq!(runs(&stand), 2);
        // The log of a pod left by an earlier run has another marker.
        let stale = "echo \"${m%-*}-1:0\"";
        let stand = Cluster {
            run: lost,
            logs: stale,
            ..Default::default()
        }
        .stand();
        assert_eq!(unverified(probe(&stand, 1).await).0, "probe_not_run");
        // A pod that did run says nothing about the next address.
        let ran = r#"echo '{"status":{"phase":"Succeeded"}}'"#;
        let stand = Cluster {
            run: lost,
            pod: ran,
            ..Default::default()
        }
        .stand();
        assert_eq!(unverified(probe(&stand, 2).await).0, "probe_not_run");
        assert_eq!(runs(&stand), 2);
        let stand = Cluster {
            run: "exit 3",
            ..Default::default()
        }
        .stand();
        let (_, detail) = unverified(probe(&stand, 1).await);
        assert!(detail.contains("exit status: 3"), "{detail}");
    }

    #[tokio::test]
    async fn a_failure_every_address_would_share_stops_the_loop() {
        for (said, reason) in [
            (KYVERNO, "probe_denied"),
            (PSA, "probe_denied"),
            (POD_FORBIDDEN, "probe_forbidden"),
        ] {
            let run = says(said);
            let stand = Cluster {
                run: &run,
                ..Default::default()
            }
            .stand();
            let (code, detail) = unverified(probe(&stand, 3).await);
            assert_eq!(code, reason, "{said}");
            assert!(detail.ends_with(said.trim_end()), "{detail}");
            assert_eq!(runs(&stand), 1, "{said}");
        }
        let run = says(NOT_STARTED);
        let pull = format!("cat <<'END'\n{PULL_POD}\nEND\n");
        let stand = Cluster {
            run: &run,
            pod: &pull,
            ..Default::default()
        }
        .stand();
        let (code, detail) = unverified(probe(&stand, 3).await);
        assert_eq!(code, "probe_image_pull");
        assert!(
            detail.contains(NOT_STARTED) && detail.contains("Back-off pulling image"),
            "{detail}"
        );
        assert!(detail.contains(PROBE_IMAGE), "{detail}");
        assert_eq!(runs(&stand), 1);
        // A pod that did not start for another reason: not known, and it would not start again.
        let unschedulable = r#"echo '{"status":{"phase":"Pending","conditions":[{"type":"PodScheduled","status":"False","message":"0/1 nodes are available: 1 Insufficient cpu."}]}}'"#;
        let stand = Cluster {
            run: &run,
            pod: unschedulable,
            ..Default::default()
        }
        .stand();
        let (code, detail) = unverified(probe(&stand, 3).await);
        assert_eq!(code, "probe_not_run");
        assert!(detail.contains("Insufficient cpu"), "{detail}");
        assert_eq!(runs(&stand), 1);
    }

    #[tokio::test]
    async fn one_address_that_was_not_tested_leaves_the_result_unknown() {
        let second = "if [ -e \"$DIR/ran\" ]; then echo \"$m:7\"; else : > \"$DIR/ran\"; echo 'error: stream closed' >&2; exit 1; fi";
        let stand = Cluster {
            run: second,
            ..Default::default()
        }
        .stand();
        let (code, detail) = unverified(probe(&stand, 2).await);
        assert_eq!(code, "probe_not_run");
        assert!(
            detail.contains("stream closed") && detail.contains("curl exit 7"),
            "{detail}"
        );
    }

    /// The container's command in a shell of this Mac, with its curl.
    async fn sh(url: &str, value: &str) -> (String, Option<i32>) {
        let out = tokio::process::Command::new("/bin/sh")
            .args(["-c", PROBE_SCRIPT, "sh", url, value, "mark"])
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .output()
            .await
            .unwrap();
        (
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
            out.status.code(),
        )
    }

    fn marked(code: i32) -> (String, Option<i32>) {
        (format!("mark:{code}"), Some(code))
    }

    async fn local() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        (listener, url)
    }

    /// Another server at the address: answers every connection with `reply`.
    async fn other_server(reply: &'static str) -> (tokio::task::JoinHandle<()>, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (listener, url) = local().await;
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock.read(&mut [0; 1024]).await;
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (server, url)
    }

    /// #415: verified is this run's value, seen by the container's command.
    #[tokio::test]
    async fn only_this_runs_listener_is_the_address() {
        let value = run_value().await.unwrap();
        assert_eq!(value.len(), 32);
        assert_ne!(value, run_value().await.unwrap());

        let (listener, url) = local().await;
        let server = tokio::spawn(answer_probe(listener, value.clone()));
        // Several connections, one after the other and together.
        assert_eq!(sh(&url, &value).await, marked(0));
        let (one, two) = tokio::join!(sh(&url, &value), sh(&url, &value));
        assert_eq!((one, two), (marked(0), marked(0)));
        assert_eq!(sh(&url, "another run's").await, marked(OTHER_ANSWER));
        server.abort();
        let _ = server.await;
        assert_eq!(sh(&url, &value).await, marked(7));

        for (reply, code) in [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                OTHER_ANSWER,
            ),
            (
                "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\n\r\n",
                OTHER_ANSWER,
            ),
            ("HTTP/1.1 401 No\r\nContent-Length: 0\r\n\r\n", 22),
            ("HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n", 63),
            ("SSH-2.0-OpenSSH_9.9\r\n", 1),
        ] {
            let (server, url) = other_server(reply).await;
            let (printed, status) = sh(&url, &value).await;
            assert_eq!((printed, status), marked(code), "{reply}");
            assert!(matches!(tested(code), Probe::Answered(_)), "{reply}");
            server.abort();
        }
    }

    /// #415: a connection that came first and says nothing does not take the address away.
    #[tokio::test]
    async fn a_silent_connection_does_not_block_the_next() {
        let (listener, url) = local().await;
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(answer_probe(listener, "v1".into()));
        let mut silent = Vec::new();
        for _ in 0..3 {
            silent.push(tokio::net::TcpStream::connect(addr).await.unwrap());
        }
        assert_eq!(sh(&url, "v1").await, marked(0));
        // As many as are answered at once: the next one waits for a place, not forever.
        for _ in silent.len()..LISTENER_CONNECTIONS {
            silent.push(tokio::net::TcpStream::connect(addr).await.unwrap());
        }
        assert_eq!(sh(&url, "v1").await, marked(0));
        server.abort();
    }

    fn confirmed(context: &str, namespace: &str) -> ConfirmedOperationTarget {
        ConfirmedOperationTarget {
            context: context.into(),
            namespace: namespace.into(),
            operation_id: None,
        }
    }

    /// #413: the namespace changes the user's cluster. Without a matching confirmation nothing
    /// is run; with one it is made where the user confirmed, whatever was saved meanwhile.
    #[test]
    fn a_namespace_is_made_only_where_it_was_confirmed() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let stand = StandIn::new(
            "echo \"$*\" >> \"$DIR/calls\"\ncase \"$*\" in *create*) echo 'kind: Namespace';; *) cat >/dev/null;; esac",
        );
        let kubectl = stand.kubectl();
        for (context, namespace, expected) in [
            ("ext", "kubemetal", confirmed("other", "kubemetal")),
            ("ext", "kubemetal", confirmed("ext", "other")),
            ("ext", "--all", confirmed("ext", "--all")),
            ("ext", "Kube_Metal", confirmed("ext", "Kube_Metal")),
            ("", "kubemetal", confirmed("", "kubemetal")),
        ] {
            let made = runtime.block_on(create_namespace_with(
                &kubectl, context, namespace, &expected,
            ));
            assert!(made.is_err(), "{context} {namespace}");
        }
        assert_eq!(stand.file("calls"), "");

        let _guard = crate::services::deploy_target::ACTIVE_TARGET_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_active(&DeployTarget::for_context("saved-meanwhile"));
        let expected = confirmed("ext", "kubemetal");
        let made = runtime.block_on(create_namespace_with(
            &kubectl,
            "ext",
            "kubemetal",
            &expected,
        ));
        set_active(&DeployTarget::for_context(colima_context()));
        assert_eq!(made, Ok(()));
        let calls = stand.file("calls");
        assert!(
            calls.contains("--context ext create namespace kubemetal"),
            "{calls}"
        );
        assert!(
            calls.contains("--context ext --request-timeout=120s apply -f -"),
            "{calls}"
        );
        assert!(!calls.contains("saved-meanwhile"), "{calls}");
    }

    /// #413: what comes from the screen or the saved file is checked before any kubectl starts.
    #[tokio::test]
    async fn a_name_that_is_not_a_namespace_starts_no_kubectl() {
        let stand = StandIn::new("echo \"$*\" >> \"$DIR/calls\"");
        let kubectl = stand.kubectl();
        let long = "a".repeat(64);
        let saved = stand.0.join("deploy-target.json");
        let bad = [
            "--all-namespaces",
            "-A",
            "",
            long.as_str(),
            "Kubemetal",
            "a-",
            "a b",
        ];
        for (context, namespace, field) in bad
            .iter()
            .map(|namespace| ("ext", *namespace, "namespace"))
            .chain([("", "kubemetal", "context"), (" ", "kubemetal", "context")])
        {
            let mut target = DeployTarget::for_context("ext");
            target.context = context.into();
            target.namespace = namespace.into();
            target.bridge = BridgeState::Verified {
                host: "10.0.0.1".into(),
            };
            let refused = [
                detect_with(&kubectl, context.into(), namespace.into(), None, loopback)
                    .await
                    .map(|_| ()),
                preflight_with(&kubectl, HANG_LIMIT, context.into(), namespace.into())
                    .await
                    .map(|_| ()),
                create_namespace_with(&kubectl, context, namespace, &confirmed(context, namespace))
                    .await,
                write_deploy_target(&saved, &target),
                target.render_args().map(|_| ()),
            ];
            for result in refused {
                let why = result.expect_err(namespace);
                let body = why.strip_prefix("invalid_target:").expect(&why);
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                assert_eq!(body["field"], field, "{why}");
            }
        }
        assert_eq!(stand.file("calls"), "");
        assert!(!saved.exists());
        for namespace in ["a", "kubemetal", "team-ml-2", &"a".repeat(63)] {
            assert_eq!(check_target("-A", namespace), Ok(()), "{namespace}");
        }
    }

    /// What a real `kubectl` prints for refusals that are not missing permissions.
    const SA_MISSING: &str = "Error from server (Forbidden): pods \"p\" is forbidden: error looking up service account kubemetal/default: serviceaccount \"default\" not found";
    const TERMINATING: &str = "Error from server (Forbidden): pods \"p\" is forbidden: unable to create new content in namespace kubemetal because it is being terminated";
    const QUOTA: &str = "Error from server (Forbidden): pods \"p\" is forbidden: failed quota: compute: must specify limits.cpu";
    const QUOTA_EXCEEDED: &str = "Error from server (Forbidden): pods \"p\" is forbidden: exceeded quota: compute, requested: limits.cpu=100m, used: limits.cpu=4, limited: limits.cpu=4";
    const DENIED_TERMINATING: &str = "Error from server: admission webhook \"w\" denied the request: pods \"p\" is forbidden: unable to create new content in namespace kubemetal because it is being terminated";
    const LIMIT_RANGE: &str = "Error from server (Forbidden): pods \"p\" is forbidden: minimum cpu usage per Container is 100m, but request is 50m";

    #[tokio::test]
    async fn only_a_missing_permission_is_called_one() {
        for (said, reason) in [
            (POD_FORBIDDEN, "probe_forbidden"),
            (QUOTA, "probe_quota"),
            (QUOTA_EXCEEDED, "probe_quota"),
            (LIMIT_RANGE, "probe_denied"),
            // The quota's usage is not computed yet: asking again is all that is needed.
            (
                "Error from server (Forbidden): pods \"p\" is forbidden: status unknown for quota: compute, resources: limits.cpu",
                "probe_not_run",
            ),
            (TERMINATING, "namespace_terminating"),
            // A policy's own words are not the server's: a denial is read first.
            (DENIED_TERMINATING, "probe_denied"),
            (
                "Error from server (Forbidden): pods \"p\" is forbidden: team frozen because it is being terminated",
                "probe_denied",
            ),
        ] {
            let run = says(said);
            let stand = Cluster {
                run: &run,
                ..Default::default()
            }
            .stand();
            assert_eq!(unverified(probe(&stand, 3).await).0, reason, "{said}");
            assert_eq!(runs(&stand), 1, "{said}");
        }
    }

    /// Right after a namespace is made its service account may not be there yet.
    #[tokio::test]
    async fn a_missing_service_account_is_waited_for_a_few_times() {
        let missing = says(SA_MISSING);
        let second = format!(
            "if [ -e \"$DIR/sa\" ]; then echo \"$m:0\"; else : > \"$DIR/sa\"; {missing}; fi"
        );
        let stand = Cluster {
            run: &second,
            ..Default::default()
        }
        .stand();
        assert_eq!(
            probe(&stand, 1).await,
            BridgeState::Verified {
                host: "127.0.0.1".into()
            }
        );
        assert_eq!(runs(&stand), 2);

        let stand = Cluster {
            run: &missing,
            ..Default::default()
        }
        .stand();
        let started = std::time::Instant::now();
        let (code, detail) = unverified(probe(&stand, 3).await);
        assert_eq!(code, "probe_not_run");
        assert!(
            detail.contains("serviceaccount \"default\" not found"),
            "{detail}"
        );
        assert_eq!(runs(&stand), 4);
        assert!(started.elapsed() >= Duration::from_secs(6));
    }

    /// Only a `curl` code of a connection that was tried and failed says "unreachable".
    #[tokio::test]
    async fn what_curl_says_decides_the_reason() {
        for (code, reason) in [
            (7, "unreachable_from_cluster"),
            (28, "unreachable_from_cluster"),
            (52, "unreachable_from_cluster"),
            (55, "unreachable_from_cluster"),
            (56, "unreachable_from_cluster"),
            (1, "other_answered"),
            (8, "other_answered"),
            (18, "other_answered"),
            (22, "other_answered"),
            (63, "other_answered"),
            (120, "other_answered"),
            (2, "probe_not_run"),
            (5, "probe_not_run"),
            (6, "probe_not_run"),
            (23, "probe_not_run"),
            (35, "probe_not_run"),
        ] {
            let run = format!("echo \"$m:{code}\"; exit {code}");
            let stand = Cluster {
                run: &run,
                ..Default::default()
            }
            .stand();
            let (got, detail) = unverified(probe(&stand, 2).await);
            assert_eq!(got, reason, "{code}");
            let said = if code == OTHER_ANSWER {
                "answered without this run's value".to_string()
            } else {
                format!("curl exit {code}")
            };
            assert!(detail.contains(&said), "{detail}");
            assert_eq!(runs(&stand), 2);
        }
    }

    /// Closing with the request unread resets the connection, which `curl` would report as a
    /// network failure (56) on an address that was reached.
    #[tokio::test]
    async fn the_listener_reads_the_request_before_it_closes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(&[b'x'; 2000]).await.unwrap();
        sock.write_all(b"\r\n\r\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let server = tokio::spawn(answer_probe(listener, "v1".into()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut said = String::new();
        sock.read_to_string(&mut said).await.expect("not reset");
        assert!(
            said.starts_with("HTTP/1.1 200 OK") && said.ends_with("\r\n\r\nv1"),
            "{said}"
        );
        server.abort();
    }

    /// The test ran and printed before `kubectl` was cut.
    #[tokio::test]
    async fn a_marker_printed_before_the_cut_is_used() {
        for (code, state) in [(0, "verified"), (7, "unreachable_from_cluster")] {
            let stand = Cluster {
                run: &format!("echo \"$m:{code}\"; {HANG}"),
                ..Default::default()
            }
            .stand();
            let got = stand
                .cut(|limit| {
                    let kubectl = stand.kubectl();
                    async move {
                        let candidates = vec!["127.0.0.1".into()];
                        let limits = (limit, HANG_LIMIT);
                        probe_candidates(
                            &kubectl,
                            limits,
                            "c",
                            "kubemetal",
                            PROBE_IMAGE,
                            candidates,
                        )
                        .await
                    }
                })
                .await;
            let text = serde_json::to_string(&got).unwrap();
            assert!(text.contains(state), "{text}");
        }
    }

    /// #415: the whole pod, as `kubectl` is asked for it.
    #[tokio::test]
    async fn the_probe_pod_meets_the_targets_rules() {
        let stand = StandIn::new(
            "case \"$*\" in *\" run \"*) printf '%s\\n' \"$@\" > \"$DIR/args\"; for a; do m=$a; done; echo \"$m:0\";; esac",
        );
        let state = probe_candidates(
            &stand.kubectl(),
            (HANG_LIMIT, HANG_LIMIT),
            "c",
            "kubemetal",
            "mirror.local/curlimages/curl:8.21.0",
            vec!["127.0.0.1".into()],
        )
        .await;
        assert!(matches!(state, BridgeState::Verified { .. }), "{state:?}");
        let args = stand.file("args");
        let args: Vec<&str> = args.split_terminator('\n').collect();
        let after = |flag: &str| args[args.iter().position(|arg| *arg == flag).unwrap() + 1];
        let pod = after("run");
        assert_eq!(after("--image"), "mirror.local/curlimages/curl:8.21.0");
        assert!(args.contains(&"--override-type=strategic"), "{args:?}");
        let overrides = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--overrides="))
            .unwrap();
        let size = serde_json::json!({ "cpu": "100m", "memory": "64Mi" });
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(overrides).unwrap(),
            serde_json::json!({
                "apiVersion": "v1",
                "metadata": { "labels": {
                    "app": "kubemetal-bridge-probe",
                    "app.kubernetes.io/name": "kubemetal-bridge-probe",
                } },
                "spec": {
                    "activeDeadlineSeconds": 120,
                    "automountServiceAccountToken": false,
                    "securityContext": {
                        "runAsNonRoot": true, "runAsUser": 65532, "runAsGroup": 65532,
                        "seccompProfile": { "type": "RuntimeDefault" },
                    },
                    "containers": [{
                        "name": pod,
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "capabilities": { "drop": ["ALL"] },
                        },
                        "resources": { "requests": size, "limits": size },
                    }],
                },
            })
        );
        // The script, then its arguments: the URL, this run's value, the marker.
        let script = args.iter().position(|arg| *arg == PROBE_SCRIPT).unwrap();
        assert_eq!(args[script - 2..script], ["sh", "-c"]);
        let [_, url, value, marker] = args[script + 1..] else {
            panic!("{args:?}");
        };
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert_eq!(value.len(), 32, "{value}");
        assert!(
            marker.starts_with("kubemetal-probe-") && !marker.contains(value),
            "{marker}"
        );
    }

    /// #415: the probe pod takes its image where `render.sh` has the stack take it. The script
    /// is run as it is, with a `kubectl` that prints the kustomization it was about to build.
    #[test]
    fn the_probe_image_follows_the_registry_rule_of_render_sh() {
        let stand = StandIn::new("cat \"$2/kustomization.yaml\"");
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/k8s/render.sh");
        let rendered = |registry: &str| {
            let out = std::process::Command::new("bash")
                .arg(&script)
                .args(["--namespace", "ns", "--keep-bridge", "--image-registry"])
                .arg(registry)
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", stand.0.to_str().unwrap()),
                )
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let (name, tag) = PROBE_IMAGE.rsplit_once(':').unwrap();
        for registry in [
            "mirror.local",
            "harbor.local:5000/proxy/hub",
            "harbor.local/",
            "10.0.0.5:5000",
        ] {
            let out = rendered(registry);
            let new_name = out
                .lines()
                .skip_while(|line| line.trim() != format!("- name: {name}"))
                .nth(1)
                .and_then(|line| line.trim().strip_prefix("newName: "))
                .expect(&out);
            let ours = probe_image(image_registry(Some(registry)).unwrap());
            assert_eq!(ours, format!("{new_name}:{tag}"), "{registry}");
        }
        assert!(!rendered("").contains("images:"));
        for none in [None, Some("")] {
            assert_eq!(probe_image(image_registry(none).unwrap()), PROBE_IMAGE);
        }
        // The stack already uses this image, so the air-gap bundle and a mirror have it.
        let stack = include_str!("../../../scripts/k8s/mlflow-deployment.yaml");
        assert!(stack.contains(&format!("image: {PROBE_IMAGE}\n")));
    }

    /// The interfaces of a test: this Mac's loopback, whatever the nodes are.
    async fn loopback(_node_ips: Vec<String>) -> Result<Vec<String>, String> {
        Ok(vec!["127.0.0.1".into()])
    }

    async fn detect(stand: &StandIn) -> BridgeState {
        let registry = Some("mirror.local".to_string());
        detect_with(
            &stand.kubectl(),
            "ext".into(),
            "kubemetal".into(),
            registry,
            loopback,
        )
        .await
        .unwrap()
    }

    /// A cluster whose `run` does what `run` says, after noting the image it was given.
    fn detecting(run: &str, pod: &str) -> StandIn {
        StandIn::new(&format!(
            "case \"$*\" in\n\
             *\" get nodes \"*) echo '{{\"items\":[]}}';;\n\
             *\" run \"*) while [ \"$1\" != --command ]; do [ \"$1\" = --image ] && echo \"$2\" > \"$DIR/image\"; shift; done; shift 2; {run};;\n\
             *\" get pod \"*) {pod};;\n\
             esac"
        ))
    }

    const MIRRORED: &str = "mirror.local/curlimages/curl:8.21.0";

    /// #415: detection end to end but for the cluster: the command the pod is given runs here
    /// against the listener, so what the listener serves is what the script compares.
    #[tokio::test]
    async fn detection_verifies_with_the_pods_own_command_and_the_registrys_image() {
        let stand = detecting(
            "unset http_proxy HTTP_PROXY ALL_PROXY all_proxy; exec \"$@\"",
            "exit 1",
        );
        assert_eq!(
            detect(&stand).await,
            BridgeState::Verified {
                host: "127.0.0.1".into()
            }
        );
        assert_eq!(stand.file("image").trim(), MIRRORED);
    }

    /// #415: a pull failure names the image that was asked for.
    #[tokio::test]
    async fn a_pull_failure_names_the_mirrored_image() {
        let pending = r#"echo '{"status":{"phase":"Pending","containerStatuses":[{"state":{"waiting":{"reason":"ImagePullBackOff"}}}]}}'"#;
        let stand = detecting(&says(NOT_STARTED), pending);
        let (code, detail) = unverified(detect(&stand).await);
        assert_eq!(code, "probe_image_pull");
        assert!(detail.starts_with(&format!("{MIRRORED}\n")), "{detail}");
    }

    /// #415: a registry nothing uses (L1 hides the field) does not stop a save.
    #[test]
    fn an_unused_registry_does_not_block_saving() {
        let stand = StandIn::new("exit 1");
        let saved = stand.0.join("deploy-target.json");
        let mut target = DeployTarget::for_context("ext");
        target.image_registry = Some("mirror".into());
        assert_eq!(write_deploy_target(&saved, &target), Ok(()));
        target.integration_level =
            Some(crate::services::deploy_target::IntegrationLevel::FullStack);
        assert!(write_deploy_target(&saved, &target).is_err());
        // Saved before this rule: it loads, and is refused where it is used.
        std::fs::write(&saved, serde_json::to_string(&target).unwrap()).unwrap();
        let loaded = read_deploy_target_file(&saved).unwrap();
        assert_eq!(loaded.image_registry.as_deref(), Some("mirror"));
    }

    /// #415: the card's registry, saved or not, is checked before anything runs.
    #[tokio::test]
    async fn a_registry_that_is_not_one_starts_no_kubectl() {
        let stand = StandIn::new("echo \"$*\" >> \"$DIR/calls\"");
        let why = detect_with(
            &stand.kubectl(),
            "ext".into(),
            "kubemetal".into(),
            Some("https://mirror.local".into()),
            loopback,
        )
        .await
        .unwrap_err();
        assert!(why.starts_with("invalid_target:"), "{why}");
        let mut target = DeployTarget::for_context("ext");
        target.image_registry = Some("a b".into());
        target.integration_level =
            Some(crate::services::deploy_target::IntegrationLevel::FullStack);
        let saved = stand.0.join("deploy-target.json");
        assert!(write_deploy_target(&saved, &target).is_err());
        assert!(!saved.exists());
        assert_eq!(stand.file("calls"), "");
    }

    #[tokio::test]
    async fn an_address_that_could_not_be_tried_leaves_the_result_unknown() {
        let stand = Cluster {
            run: "echo \"$m:7\"; exit 7",
            ..Default::default()
        }
        .stand();
        // 192.0.2.1 (TEST-NET-1) is no address of this Mac: the listener cannot be bound.
        let candidates = vec!["192.0.2.1".into(), "127.0.0.1".into()];
        let limits = (HANG_LIMIT, HANG_LIMIT);
        let state = probe_candidates(
            &stand.kubectl(),
            limits,
            "c",
            "kubemetal",
            PROBE_IMAGE,
            candidates,
        )
        .await;
        let (code, detail) = unverified(state);
        assert_eq!(code, "probe_not_run");
        assert!(
            detail.contains("failed to bind") && detail.contains("curl exit 7"),
            "{detail}"
        );
    }

    /// The same confirmed operation asked twice runs once.
    #[tokio::test]
    async fn a_finished_creation_is_not_run_again() {
        let stand = StandIn::new(
            "echo \"$*\" >> \"$DIR/calls\"\ncase \"$*\" in *create*) echo 'kind: Namespace';; *) cat >/dev/null;; esac",
        );
        let mut expected = confirmed("ext-guard", "kubemetal");
        expected.operation_id = Some("op-create-413".into());
        for _ in 0..2 {
            let made =
                create_namespace_with(&stand.kubectl(), "ext-guard", "kubemetal", &expected).await;
            assert_eq!(made, Ok(()));
        }
        assert_eq!(stand.file("calls").matches(" apply ").count(), 1);
    }
}
