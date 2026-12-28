//! 배포 대상 선택·사전점검·브리지 탐지 IPC.
//!
//! 사전점검과 탐지는 **전부 실측**이다. 조회에 실패하면 실패를 그대로 올린다 —
//! "아마 될 것"을 상태로 반환하지 않는다(D22–D25).

use crate::services::bounded::{
    check_command, full_error, is_timeout, run_error, shown_error, Kubectl, Op, PROBE_LIMIT,
    READ_LIMIT, REQUEST_READ_LIMIT,
};
use std::net::Ipv4Addr;
use std::time::Duration;
use tauri::Manager;

use crate::commands::kagent::{resolve_kagent_install_context, KAGENT_NAMESPACE};
use crate::services::deploy_operation::{
    build_kagent_install_summary, build_operation_summary, DeployAction, OperationSummary,
};
use crate::services::deploy_target::{
    bridge_candidates, colima_context, parse_ifconfig, set_active, BridgeState, DeployTarget,
};
use crate::services::process::external_command;

const TARGET_FILE: &str = "deploy-target.json";

/// 브리지 프로브에 쓰는 이미지. mlflow initContainer가 이미 쓰는 이미지라 폐쇄망 번들에
/// 별도 항목을 추가하지 않아도 된다.
const PROBE_IMAGE: &str = "docker.io/curlimages/curl:8.21.0";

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
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            format!("failed to parse {TARGET_FILE}: {e}. Please re-select the deploy target.")
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(DeployTarget::for_context(colima_context()))
        }
        Err(e) => Err(format!("failed to read {TARGET_FILE}: {e}")),
    }
}

#[tauri::command]
pub async fn save_deploy_target(
    app: tauri::AppHandle,
    target: DeployTarget,
) -> Result<DeployTarget, String> {
    let path = target_path(&app)?;
    let text = serde_json::to_string_pretty(&target).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("failed to save {TARGET_FILE}: {e}"))?;
    set_active(&target);
    Ok(target)
}

/// 파괴적 액션(`provision_mlops_stack`/`install_kagent`/`start_cluster`/`stop_cluster`)
/// 실행 직전 프런트가 호출해 확인 요약을 받는다(이슈 #18 축소 스코프). 읽기 전용 —
/// kubectl/helm/colima 변경 명령을 실행하지 않는다.
///
/// `context`는 `install_kagent`의 kubeconfig 선택기 값과 같은 축이며, **InstallKagent에만
/// 쓰인다** — `resolve_kagent_install_context`로 install_kagent과 정확히 같은 규칙으로
/// 해석해, 두 경로가 서로 다른 컨텍스트/네임스페이스를 보여주는 일을 막는다(#18 리뷰:
/// 이전에는 요약이 항상 저장된 `DeployTarget`을 보여줘 드롭다운에서 고른 값과 어긋났다).
/// 그 외 액션(`provision_mlops_stack`/`start_cluster`/`stop_cluster`)은 이 인자를 무시하고
/// 기존 `get_deploy_target`(D26)/colima 고정 해석을 그대로 쓴다 — 네임스페이스·컨텍스트를
/// 여기서 새로 하드코딩하지 않는다. 확인 다이얼로그 UI 자체는 이 커맨드의 스코프 밖.
#[tauri::command]
pub async fn describe_deploy_operation(
    app: tauri::AppHandle,
    action: String,
    context: Option<String>,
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
    }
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

#[tauri::command]
pub async fn detect_host_bridge(context: String, namespace: String) -> Result<BridgeState, String> {
    if context == colima_context() {
        // D10 실측값이 이미 있다. 추가 탐지는 불필요하고, DNS 이름이라 인터페이스 계산 대상도 아니다.
        return Ok(BridgeState::KeepBase);
    }

    let nodes = kubectl_json(&context, &["get", "nodes", "-o", "json"]).await?;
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

    let candidates = detect_bridge_candidates(&node_ips).await?;
    if candidates.is_empty() {
        return Ok(BridgeState::Unverified {
            candidates,
            reason_code: "no_interface_candidates".into(),
            detail: None,
        });
    }

    let kubectl = Kubectl::find()?;
    Ok(probe_candidates(&kubectl, PROBE_LIMITS, &context, &namespace, candidates).await)
}

/// The probe pod run's limit, then that of removing a pod it left.
const PROBE_LIMITS: (Duration, Duration) = (PROBE_LIMIT, READ_LIMIT);

async fn probe_candidates(
    kubectl: &Kubectl,
    limits: (Duration, Duration),
    context: &str,
    namespace: &str,
    candidates: Vec<String>,
) -> BridgeState {
    let mut failures = Vec::new();
    for candidate in &candidates {
        match probe_candidate(kubectl, limits, context, namespace, candidate).await {
            Ok(true) => {
                return BridgeState::Verified {
                    host: candidate.clone(),
                }
            }
            Ok(false) => failures.push(format!("{candidate}: unreachable from cluster")),
            // The cluster did not finish a probe: nothing is known about this address, and the
            // next one would wait just as long.
            Err(e) if is_timeout(&e) => {
                return BridgeState::Unverified {
                    candidates,
                    reason_code: "probe_timeout".into(),
                    detail: Some(e),
                }
            }
            Err(e) => failures.push(format!("{candidate}: {e}")),
        }
    }

    BridgeState::Unverified {
        candidates,
        reason_code: "unreachable_from_cluster".into(),
        // macOS 방화벽이 수신을 차단했을 가능성이 detail의 흔한 원인이다 — 사람이 읽는
        // 문장이 아니라 후보별 실패 사유를 " / "로 이어붙인 진단 텍스트다.
        detail: Some(failures.join(" / ")),
    }
}

/// 후보 주소에 임시 리스너를 띄우고, 클러스터 안에서 파드로 접속을 시도한다.
/// 호스트에서만 확인하면 아무 의미가 없다 — 검증의 주체는 **클러스터**여야 한다.
async fn probe_candidate(
    kubectl: &Kubectl,
    (limit, cleanup_limit): (Duration, Duration),
    context: &str,
    namespace: &str,
    candidate: &str,
) -> Result<bool, String> {
    // 0.0.0.0이 아니라 후보 주소에만 바인드한다 — 노출 범위를 그 인터페이스로 제한.
    let listener = tokio::net::TcpListener::bind(format!("{candidate}:0"))
        .await
        .map_err(|e| format!("failed to bind listener: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let server = tokio::spawn(async move {
        // 프로브 파드 한 번의 접속만 받으면 된다.
        if let Ok((mut sock, _)) = listener.accept().await {
            use tokio::io::AsyncWriteExt;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
            let _ = sock.flush().await;
        }
    });

    let pod = format!("kubemetal-bridge-probe-{port}");
    let url = format!("http://{candidate}:{port}/");
    let args = [
        "--context",
        context,
        "--request-timeout=120s",
        "run",
        &pod,
        "-n",
        namespace,
        "--image",
        PROBE_IMAGE,
        "--restart=Never",
        "--attach",
        "--rm",
        "--quiet",
        "--command",
        "--",
        "curl",
        "-sf",
        "-m",
        "10",
        &url,
    ];
    let result = kubectl.run(args, None, limit).await;

    server.abort();

    // 파드가 남아 있으면 다음 탐지가 이름 충돌로 실패한다. --rm이 실패했을 경우를 대비해 정리.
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
    let _ = kubectl.run(cleanup, None, cleanup_limit).await;

    let output = result.map_err(|e| {
        run_error(
            e,
            "failed to run probe pod",
            Op::Probe,
            candidate,
            &check_command(&["--context", context, "get", "pod", &pod, "-n", namespace]),
        )
    })?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // 이미지를 못 받은 것과 네트워크가 안 통한 것은 원인이 다르다 — 구분해서 올린다.
    if stderr.contains("ImagePull") || stderr.contains("ErrImagePull") {
        return Err(format!(
            "could not verify: failed to pull probe image ({PROBE_IMAGE}): {}",
            full_error(&stderr)
        ));
    }
    Ok(false)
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
    use crate::services::bounded::tests::{cut_body, fails_saying, StandIn, HANG};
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
                "echo \"$@\" >> \"$DIR/calls\"\ncase \"$*\" in *\" delete pod \"*) {cleanup};; *) {HANG};; esac"
            ));
            let state = stand
                .cut(|limit| {
                    let kubectl = stand.kubectl();
                    let _ = std::fs::remove_file(stand.0.join("calls"));
                    async move {
                        let candidates = vec!["127.0.0.1".into(), "127.0.0.1".into()];
                        let limits = (limit, Duration::from_millis(200));
                        probe_candidates(&kubectl, limits, "c", "ns", candidates).await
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

    #[tokio::test]
    async fn a_failed_probe_image_pull_shows_everything_it_said() {
        let said = "error: timed out waiting for the condition\nWarning Failed: ErrImagePull\nregistry said no";
        let stand = StandIn::new(&fails_saying(said));
        let why = probe_candidate(
            &stand.kubectl(),
            (HANG_LIMIT, HANG_LIMIT),
            "c",
            "ns",
            "127.0.0.1",
        )
        .await
        .unwrap_err();
        assert!(why.ends_with(said), "{why}");
    }
}
