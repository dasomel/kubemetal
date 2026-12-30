use serde::{Deserialize, Serialize};
use std::time::Duration;
use tauri::Manager;

use crate::commands::kagent::KAGENT_NAMESPACE;
use crate::services::bounded::{
    check_command, full_error, redacted, run, run_error, run_uncut, shell_command, shown_error,
    timeout_error, with_recovery, Kubectl, Op, RunError, AIRGAP_DOWNLOAD_LIMIT,
    AIRGAP_INSTALL_LIMIT, COLIMA_START_WAIT, COLIMA_STOP_WAIT, READ_LIMIT,
};
use crate::services::lifecycle_guard::{self, Operation};
use crate::services::process::{
    colima_command, colima_context, colima_profile, external_command, k3s_listen_port,
    resolve_bundled_resource,
};

/// colima 0.10.x `status --json` 실측 스키마: 기동 중일 때만 exit 0 + stdout에
/// 평면 JSON({"kubernetes":true,...})을 출력하고, 미기동이면 exit 1 + stdout 없음 +
/// stderr에 "colima [profile=…] is not running". "status" 필드는 존재하지 않는다.
#[derive(Debug, Deserialize)]
struct ColimaStatusRaw {
    #[serde(default)]
    kubernetes: bool,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ClusterStatus {
    pub is_running: bool,
    pub kubernetes_active: bool,
    pub mlflow_ready: bool,
    pub seaweedfs_ready: bool,
    pub artifact_store_wired: bool,
    pub mlflow_progressing: bool,
    pub seaweedfs_progressing: bool,
    pub stack_provisioned: bool,
    /// D63: `kubectl get deploy`가 실패했거나 응답을 읽을 수 없을 때의 실제 에러. 값이 있으면
    /// 위 스택 필드는 관측값이 아니다 — "미배포"로 읽으면 안 된다(D22).
    pub stack_probe_error: Option<String>,
    /// D63: `colima status`가 "미기동"을 확인해 주지 않고 실패했거나 출력을 읽을 수 없을 때의
    /// 에러. 값이 있으면 `is_running: false`를 포함한 위 필드는 관측값이 아니다(D22).
    pub status_probe_error: Option<String>,
    /// #412: a `colima start` or `stop` that failed after it was no longer waited for. Gone with
    /// the next start or stop, and (#419) once the VM is observed where it was meant to be.
    pub vm_change_error: Option<String>,
    /// #412: `start_cluster` or `stop_cluster` while that `colima` command still runs, one of an
    /// earlier app run included.
    pub vm_change_running: Option<String>,
    /// #412: that command's pid once it has run past the wait limit, so that the screen can say
    /// how to look at it and end it. It is never ended by the app.
    pub vm_change_overdue_pid: Option<u32>,
    /// #419: with that pid, how long it has been running (wall clock, sleep included).
    pub vm_change_running_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StackDeployments {
    mlflow_ready: bool,
    seaweedfs_ready: bool,
    artifact_store_wired: bool,
    mlflow_progressing: bool,
    seaweedfs_progressing: bool,
    stack_provisioned: bool,
}

fn stack_from_kubectl(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<StackDeployments, String> {
    if !success {
        return Err(format!(
            "kubectl get deploy failed: {}",
            shown_error(&String::from_utf8_lossy(stderr))
        ));
    }
    let json: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|e| format!("kubectl get deploy returned unreadable JSON: {e}"))?;
    if !json["items"].is_array() {
        return Err("kubectl get deploy returned no items list".to_string());
    }
    Ok(parse_stack_deployments(&json))
}

fn parse_stack_deployments(json: &serde_json::Value) -> StackDeployments {
    let items = json["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let find_deploy = |name: &str| {
        items
            .iter()
            .find(|d| d["metadata"]["name"].as_str() == Some(name))
    };
    let is_ready = |name: &str| {
        find_deploy(name)
            .and_then(|d| d["status"]["availableReplicas"].as_u64())
            .unwrap_or(0)
            > 0
    };
    // K8s Deployment Progressing condition remains True with reason=NewReplicaSetAvailable
    // once rollout completes (including replicas=0); only active rollouts count as progressing.
    let is_progressing = |name: &str| {
        find_deploy(name)
            .and_then(|d| d["status"]["conditions"].as_array())
            .is_some_and(|conds| {
                conds.iter().any(|c| {
                    c["type"].as_str() == Some("Progressing")
                        && c["status"].as_str() == Some("True")
                        && c["reason"].as_str() != Some("NewReplicaSetAvailable")
                })
            })
    };
    // mlflow Deployment 컨테이너 env에 MLFLOW_S3_ENDPOINT_URL이 있으면
    // SeaweedFS(S3) 아티팩트 스토어가 연동된 것으로 판정 — 추가 kubectl 호출 없이
    // 위에서 이미 가져온 deploy JSON을 재사용한다.
    let artifact_store_wired = find_deploy("mlflow")
        .and_then(|d| d["spec"]["template"]["spec"]["containers"].as_array())
        .is_some_and(|containers| {
            containers.iter().any(|c| {
                c["env"].as_array().is_some_and(|envs| {
                    envs.iter()
                        .any(|e| e["name"].as_str() == Some("MLFLOW_S3_ENDPOINT_URL"))
                })
            })
        });
    let stack_provisioned = find_deploy("mlflow").is_some() || find_deploy("seaweedfs").is_some();

    StackDeployments {
        mlflow_ready: is_ready("mlflow"),
        seaweedfs_ready: is_ready("seaweedfs"),
        artifact_store_wired,
        mlflow_progressing: is_progressing("mlflow"),
        seaweedfs_progressing: is_progressing("seaweedfs"),
        stack_provisioned,
    }
}

/// VM이 기동 중으로 관측되지 않았을 때의 상태. 스택은 조회하지 않았다.
fn not_running_status(status_probe_error: Option<String>) -> ClusterStatus {
    ClusterStatus {
        is_running: false,
        kubernetes_active: false,
        mlflow_ready: false,
        seaweedfs_ready: false,
        artifact_store_wired: false,
        mlflow_progressing: false,
        seaweedfs_progressing: false,
        stack_provisioned: false,
        stack_probe_error: None,
        status_probe_error,
        vm_change_error: None,
        vm_change_running: None,
        vm_change_overdue_pid: None,
        vm_change_running_seconds: None,
    }
}

/// `colima status --json` 결과 해석. `Err`는 기동 중으로 읽지 못한 상태이며, colima가
/// "is not running"이라고 말한 경우만 `status_probe_error` 없이 중지로 본다(D22/D63).
fn read_colima_status(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<ColimaStatusRaw, Box<ClusterStatus>> {
    if success {
        return serde_json::from_slice(stdout).map_err(|e| {
            Box::new(not_running_status(Some(format!(
                "colima status returned unreadable JSON: {e}"
            ))))
        });
    }
    let stderr = String::from_utf8_lossy(stderr);
    // "docker daemon is not running" 같은 다른 구성요소의 실패는 VM 중지의 증거가 아니다.
    let confirmed_stopped = stderr.lines().any(|line| {
        line.contains("colima") && line.contains("is not running") && !line.contains("daemon")
    });
    Err(Box::new(not_running_status((!confirmed_stopped).then(
        || format!("colima status failed: {}", shown_error(&stderr)),
    ))))
}

/// `get_cluster_status`가 스택을 조회하는 kubectl 인자.
///
/// 이 조회는 colima의 상태이므로 네임스페이스도 colima 컨텍스트의 것이어야 한다.
/// `active_context()`는 저장된 배포 대상의 네임스페이스라, 외부 대상(`kubemetal`, D26)이
/// 저장돼 있으면 colima의 `default`에 있는 스택을 놓친다(#374). colima 대상에 지정한
/// 커스텀 네임스페이스는 `namespace_for_context`가 유지한다.
fn stack_query_args() -> [String; 8] {
    let namespace = crate::services::deploy_target::namespace_for_context(colima_context());
    [
        "--context",
        colima_context(),
        "get",
        "deploy",
        "-n",
        &namespace,
        "-o",
        "json",
    ]
    .map(String::from)
}

/// The stack as observed. When it was not, the second value says why, and the first is no
/// observation (D63). `Err` only when kubectl could not be run.
async fn probe_stack(
    kubectl: &Kubectl,
    limit: Duration,
) -> Result<(StackDeployments, Option<String>), String> {
    let args = stack_query_args();
    let (context, namespace) = (&args[1], &args[5]);
    let output = match kubectl.run(&args, None, limit).await {
        Ok(output) => output,
        Err(RunError::Io(e)) => return Err(format!("kubectl get deploy failed: {e}")),
        Err(RunError::TimedOut { limit, .. }) => {
            let target = format!("{context}/{namespace}");
            let check = check_command(&["--context", context, "get", "deploy", "-n", namespace]);
            let why = timeout_error(Op::Read, &target, limit, &check, b"");
            return Ok((StackDeployments::default(), Some(why)));
        }
    };
    Ok(
        match stack_from_kubectl(output.status.success(), &output.stdout, &output.stderr) {
            Ok(stack) => (stack, None),
            Err(e) => (StackDeployments::default(), Some(e)),
        },
    )
}

/// Whether the app's own VM is known not to be serving: Colima says it is stopped, or it has
/// no kubeconfig context yet and is not observed running. `false` when neither could be
/// observed.
pub(crate) async fn app_vm_down(
    kubectl: &Kubectl,
    colima: Result<tokio::process::Command, String>,
    context: &str,
    limit: Duration,
) -> bool {
    let listed = list_contexts(kubectl, limit).await;
    let no_context = listed.is_ok_and(|known| !known.iter().any(|known| known == context));
    let Ok(mut colima) = colima else {
        return no_context;
    };
    colima.args(["status", "--json"]);
    let Ok(output) = run(colima, None, limit).await else {
        return no_context;
    };
    match read_colima_status(output.status.success(), &output.stdout, &output.stderr) {
        Ok(_) => false,
        Err(status) => no_context || status.status_probe_error.is_none(),
    }
}

#[tauri::command]
pub async fn get_cluster_status() -> Result<ClusterStatus, String> {
    let record = lifecycle_record().ok();
    let now = std::time::UNIX_EPOCH
        .elapsed()
        .map_err(|e| format!("system clock: {e}"))?
        .as_secs();
    cluster_status(
        colima_command()?,
        READ_LIMIT,
        record.as_deref(),
        now,
        &VM_FAILURE,
    )
    .await
}

async fn cluster_status(
    colima: tokio::process::Command,
    limit: Duration,
    record: Option<&std::path::Path>,
    now: u64,
    failed: &VmFailure,
) -> Result<ClusterStatus, String> {
    let told = || {
        failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let before = told().clone();
    let mut status = read_cluster_status(colima, limit).await?;
    let running = record.and_then(lifecycle_guard::running);
    let overdue = running.as_ref().and_then(|run| {
        let ran = now.saturating_sub(run.start_time);
        (ran >= wait_of(&run.operation).as_secs()).then_some((run.pid?, ran))
    });
    status.vm_change_overdue_pid = overdue.map(|(pid, _)| pid);
    status.vm_change_running_seconds = overdue.map(|(_, ran)| ran);
    status.vm_change_running = running.map(|run| run.operation);
    let mut failure = told();
    // #419: one that arrived during the read is newer than what was observed.
    if *failure == before && failure.as_deref().is_some_and(|why| made(why, &status)) {
        *failure = None;
    }
    status.vm_change_error = failure.clone();
    Ok(status)
}

/// Whether the VM is observed where the failed `colima start` or `stop` was meant to bring it.
fn made(failure: &str, status: &ClusterStatus) -> bool {
    status.status_probe_error.is_none()
        // `colima start` always asks for Kubernetes: a VM up without it is not what was asked.
        && ((failure.starts_with("colima start:") && status.is_running && status.kubernetes_active)
            || (failure.starts_with("colima stop:") && !status.is_running))
}

async fn read_cluster_status(
    mut colima: tokio::process::Command,
    limit: Duration,
) -> Result<ClusterStatus, String> {
    colima.args(["status", "--json"]);
    let output = match run(colima, None, limit).await {
        Ok(output) => output,
        Err(RunError::Io(e)) => return Err(format!("colima execution failed: {e}")),
        // #412: not read, which is neither stopped nor running (D22).
        Err(e @ RunError::TimedOut { .. }) => {
            return Ok(not_running_status(Some(colima_error(
                e,
                Op::ColimaStatus,
                limit,
            ))));
        }
    };

    let raw = match read_colima_status(output.status.success(), &output.stdout, &output.stderr) {
        Ok(raw) => raw,
        Err(status) => return Ok(*status),
    };

    let is_running = true; // exit 0 + JSON 출력 = 기동 중 (미기동은 위에서 조기 반환)
    let kubernetes_active = raw.kubernetes;

    let (stack, stack_probe_error) = if kubernetes_active {
        probe_stack(&Kubectl::find()?, READ_LIMIT).await?
    } else {
        (StackDeployments::default(), None)
    };

    Ok(ClusterStatus {
        is_running,
        kubernetes_active,
        mlflow_ready: stack.mlflow_ready,
        seaweedfs_ready: stack.seaweedfs_ready,
        artifact_store_wired: stack.artifact_store_wired,
        mlflow_progressing: stack.mlflow_progressing,
        seaweedfs_progressing: stack.seaweedfs_progressing,
        stack_provisioned: stack.stack_provisioned,
        stack_probe_error,
        status_probe_error: None,
        vm_change_error: None,
        vm_change_running: None,
        vm_change_overdue_pid: None,
        vm_change_running_seconds: None,
    })
}

fn clamp_vm_resources_with(
    cpu: u32,
    memory: u32,
    sys: Result<sysinfo::System, sysinfo::Error>,
) -> Result<(u32, u32), String> {
    let mut sys =
        sys.map_err(|e| format!("Failed to inspect host resources for VM sizing: {e}"))?;
    sys.refresh_memory();
    sys.refresh_cpu_usage();
    let host_ram_gb = sys.total_memory() / 1024 / 1024 / 1024;
    let host_cores = sys.cpus().len().max(1) as u32;
    let max_memory_gb: u64 = match host_ram_gb {
        0..=23 => 4,
        24..=55 => 8,
        _ => 12,
    };
    let memory = memory.min(max_memory_gb as u32).max(1);
    let cpu = cpu.clamp(1, host_cores);
    Ok((cpu, memory))
}

#[tauri::command]
pub async fn start_cluster(cpu: u32, memory: u32) -> Result<(), String> {
    let (cpu, memory) = clamp_vm_resources_with(cpu, memory, sysinfo::System::new_all())?;

    let mut colima = colima_command()?;
    colima.args([
        "start",
        "--cpu",
        &cpu.to_string(),
        "--memory",
        &memory.to_string(),
        "--vm-type=vz",
        "--mount-type=virtiofs",
        "--kubernetes",
        "--k3s-listen-port",
        &k3s_listen_port().to_string(),
    ]);
    change_vm(colima, VmChange::Start, &lifecycle_record()?, &VM_FAILURE).await
}

#[tauri::command]
pub async fn stop_cluster() -> Result<(), String> {
    let mut colima = colima_command()?;
    colima.arg("stop");
    change_vm(colima, VmChange::Stop, &lifecycle_record()?, &VM_FAILURE).await
}

/// Why the last `colima start` or `stop` failed after it was no longer waited for.
type VmFailure = std::sync::Mutex<Option<String>>;
static VM_FAILURE: VmFailure = std::sync::Mutex::new(None);

/// Where the change under way is on record, so that it is seen across app restarts.
fn lifecycle_record() -> Result<std::path::PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(std::path::PathBuf::from(home)
        .join(".kubemetal")
        .join("run")
        .join(format!("colima-{}.json", colima_profile()?)))
}

/// What changes the VM: which lifecycle guard it takes, how long it is waited for and what the
/// screen is told when there is no answer.
#[derive(Debug, Clone, Copy)]
enum VmChange {
    Start,
    Stop,
}

impl VmChange {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }

    fn parts(self) -> (Operation, Op, Duration) {
        match self {
            Self::Start => (Operation::StartCluster, Op::ColimaStart, COLIMA_START_WAIT),
            Self::Stop => (Operation::StopCluster, Op::ColimaStop, COLIMA_STOP_WAIT),
        }
    }
}

/// How long the recorded `operation` is waited for. One this build does not know gets the
/// longer wait.
fn wait_of(operation: &str) -> Duration {
    match operation {
        "stop_cluster" => COLIMA_STOP_WAIT,
        _ => COLIMA_START_WAIT,
    }
}

/// How long a change waits for a record lock that another app instance holds.
const RECORD_WAIT: Duration = Duration::from_secs(5);

/// A `colima start` or `stop`. Colima is not reentrant, so the lifecycle guard is kept for as
/// long as the command runs, answered or not.
async fn change_vm(
    colima: tokio::process::Command,
    change: VmChange,
    record: &std::path::Path,
    failed: &'static VmFailure,
) -> Result<(), String> {
    let (operation, op, wait) = change.parts();
    let since = tokio::time::Instant::now();
    let guard = loop {
        match lifecycle_guard::acquire(operation, record) {
            Err(e) if lifecycle_guard::is_record_busy(&e) && since.elapsed() < RECORD_WAIT => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            done => break done,
        }
    }?;
    let set = |why| {
        *failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = why;
    };
    set(None);
    let verb = change.verb();
    let late = move |output: std::io::Result<std::process::Output>| {
        let why = match output {
            Ok(output) if output.status.success() => None,
            Ok(output) => Some(full_error(&String::from_utf8_lossy(&output.stderr))),
            Err(e) => Some(e.to_string()),
        };
        set(why.map(|why| format!("colima {verb}: {why}")));
    };
    let output = run_uncut(
        colima,
        wait,
        guard,
        |guard, pid| guard.record_child(operation, pid),
        late,
    )
    .await
    .map_err(|e| colima_error(e, op, wait))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(full_error(&String::from_utf8_lossy(&output.stderr)))
    }
}

/// A `colima` run without an answer as the screen's code (D31).
fn colima_error(error: RunError, op: Op, limit: Duration) -> String {
    let profile = match colima_profile() {
        Ok(profile) => profile,
        Err(e) => return e,
    };
    let check = shell_command("colima", &["status", "--profile", profile]);
    let target = format!("colima/{profile}");
    match error {
        RunError::TimedOut { .. } => timeout_error(op, &target, limit, &check, b""),
        RunError::Io(e) => format!("colima execution failed: {e}"),
    }
}

/// kubeconfig에 실제로 등록된 컨텍스트만 반환한다. 조회 실패는 에러로 올린다 —
/// 존재하지 않는 컨텍스트를 폴백으로 지어내면 UI가 없는 클러스터를 있는 것처럼 표시한다.
#[tauri::command]
pub async fn list_kubeconfig_contexts() -> Result<Vec<String>, String> {
    list_contexts(&Kubectl::find()?, READ_LIMIT).await
}

async fn list_contexts(kubectl: &Kubectl, limit: Duration) -> Result<Vec<String>, String> {
    let output = kubectl
        .run(["config", "get-contexts", "-o", "name"], None, limit)
        .await
        .map_err(|e| {
            run_error(
                e,
                "kubectl config get-contexts failed",
                Op::Contexts,
                "kubeconfig",
                &check_command(&["config", "get-contexts"]),
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "kubectl config get-contexts failed: {}",
            shown_error(&String::from_utf8_lossy(&output.stderr))
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct AirgapAssetItem {
    pub category: String,
    pub name: String,
    pub version: String,
    pub file_name: String,
    pub exists: bool,
    pub size_mb: f64,
    /// 손상 파일은 MB로 반올림하면 실제 크기가 0으로 뭉개진다 — 정확한 바이트를 함께 준다.
    pub size_bytes: u64,
    /// 파일은 있는데 유효한 산출물로 보기엔 너무 작은 경우. 실기기에서 발견(2026-07-25):
    /// 구버전 다운로더의 `curl ... || true`가 남긴 9바이트 `Not Found` 본문이
    /// `binaries/kubescape`로 저장돼 UI가 "보유 (0 MB)"로 보고하고 있었다.
    pub corrupt: bool,
}

/// 이보다 작은 파일은 바이너리·차트(.tgz)·이미지 아카이브(.tar.gz) 어느 쪽으로도 유효할 수
/// 없다. 자산별 실제 크기를 추정하는 대신, 어떤 산출물에도 적용되는 하한만 둔다.
const MIN_VALID_ASSET_BYTES: u64 = 1024;

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct AirgapStatusReport {
    pub airgap_dir: String,
    pub total_assets_count: usize,
    pub downloaded_count: usize,
    pub total_size_mb: f64,
    pub assets: Vec<AirgapAssetItem>,
}

/// 매니페스트에 선언되지 않는 자산 — Helm 차트가 배포하는 이미지, 바이너리, 차트 자체.
/// 형식: (category, 표시 이름, 버전, 번들 내 상대경로)
const STATIC_AIRGAP_TARGETS: [(&str, &str, &str, &str); 11] = [
    (
        "Binary",
        "K3s Kubernetes Engine",
        "v1.28.2 (arm64)",
        "binaries/k3s",
    ),
    (
        "Binary",
        "Kubescape Security CLI",
        "v3.0.0",
        "binaries/kubescape",
    ),
    // CRD 차트는 본 차트의 선행 조건이다(D33 개정 2) — 이것 없이는 폐쇄망 최초 설치가
    // helm 렌더 단계에서 죽는다. 번들에 빠져 있으면 상태 화면이 "완비"라고 말하게 된다.
    (
        "Helm Chart",
        "kagent CRD Helm Chart",
        "0.9.12",
        "charts/kagent-crds-0.9.12.tgz",
    ),
    (
        "Helm Chart",
        "kagent Helm Chart",
        "0.9.12",
        "charts/kagent-0.9.12.tgz",
    ),
    (
        "Container Image",
        "kagent Controller Image",
        "0.9.12",
        "images/cr.kagent.dev_kagent-dev_kagent_controller_0.9.12.tar.gz",
    ),
    (
        "Container Image",
        "kagent Declarative App Image",
        "0.9.12",
        "images/cr.kagent.dev_kagent-dev_kagent_app_0.9.12.tar.gz",
    ),
    (
        "Container Image",
        "kagent UI Dashboard Image",
        "0.9.12",
        "images/cr.kagent.dev_kagent-dev_kagent_ui_0.9.12.tar.gz",
    ),
    (
        "Container Image",
        "kagent Tools Server Image",
        "0.2.1",
        "images/ghcr.io_kagent-dev_kagent_tools_0.2.1.tar.gz",
    ),
    (
        "Container Image",
        "kmcp Controller Image",
        "0.3.0",
        "images/ghcr.io_kagent-dev_kmcp_controller_0.3.0.tar.gz",
    ),
    // kagent이 요구하는 Postgres. 다운로더는 받아왔지만 이 목록에 없어 상태 화면이 존재를
    // 검사하지 않던 자산이다 — static_airgap_targets_match_images_helm_txt가 잡아냈다.
    (
        "Container Image",
        "kagent Postgres Database",
        "18.3-alpine",
        "images/postgres_18.3-alpine.tar.gz",
    ),
    // 태그를 고정한다(이슈 #5) — `latest`는 수집 시점마다 다른 내용을 받아오므로
    // "번들은 불변"이라는 전제가 성립하지 않는다. 저장소 전체에서 유일한 `latest`였다.
    (
        "Container Image",
        "Trivy Vulnerability Scanner",
        "0.69.3",
        "images/aquasec_trivy_0.69.3.tar.gz",
    ),
];

/// `docker save`가 만든 파일명 규칙 — 다운로더의 `tr '/:' '_'`와 동일해야 한다.
fn image_archive_name(image: &str) -> String {
    let safe: String = image
        .chars()
        .map(|c| if c == '/' || c == ':' { '_' } else { c })
        .collect();
    format!("images/{safe}.tar.gz")
}

/// K8s 매니페스트의 `image:` 라인에서 (이미지 전체, 태그)를 뽑는다. 번들에 무엇이 있어야
/// 하는지의 **단일 출처는 매니페스트**다 — Rust와 셸에 목록을 따로 적어두면 매니페스트가
/// 올라갈 때 조용히 어긋난다(실측 2026-07-25: mlflow/seaweedfs가 구버전으로 굳고
/// prefect/curl은 누락돼 폐쇄망 설치가 ImagePullBackOff로 깨지는 상태였다).
fn images_from_manifests(manifest_dir: &std::path::Path) -> Vec<String> {
    let mut images = Vec::new();
    let Ok(entries) = std::fs::read_dir(manifest_dir) else {
        return images;
    };
    let mut files: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    files.sort();

    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let trimmed = line.trim_start();
            // 주석과 `imagePullPolicy:` 같은 유사 키를 배제하기 위해 정확히 `image:`만 본다.
            if trimmed.starts_with('#') {
                continue;
            }
            let key = trimmed.strip_prefix("- ").unwrap_or(trimmed);
            if let Some(rest) = key.strip_prefix("image:") {
                let image = rest.trim().trim_matches('"').trim_matches('\'');
                if !image.is_empty() && !images.iter().any(|i| i == image) {
                    images.push(image.to_string());
                }
            }
        }
    }
    images
}

/// The rendered stack that `install_from_airgap.sh` applies and refuses to start without
/// (#352). Mirrors `BUNDLE_STACK_MANIFEST` in `scripts/airgap/lib.sh`.
const AIRGAP_STACK_MANIFEST: &str = "manifests/kubemetal-stack.yaml";

/// Where to read the stack's images from: the bundle's rendered stack, or the app's own
/// manifests when the bundle has none (never collected, or from before #352). An empty or
/// old `manifests/` must not shrink the list, or an unusable bundle reads as complete (D22).
fn airgap_manifest_dir(
    airgap_dir: &std::path::Path,
    resource_dir: &std::path::Path,
) -> std::path::PathBuf {
    let stack = airgap_dir.join(AIRGAP_STACK_MANIFEST);
    let source = if stack.is_file() {
        stack
    } else {
        // Resolved through a file: the resolver only recognises files inside a `.app`.
        resolve_bundled_resource(resource_dir, "scripts/k8s/kustomization.yaml")
    };
    source.with_file_name("")
}

#[tauri::command]
pub async fn get_airgap_status(app: tauri::AppHandle) -> Result<AirgapStatusReport, String> {
    let home_str =
        std::env::var("HOME").map_err(|_| "HOME environment variable not found.".to_string())?;
    let airgap_dir = std::path::PathBuf::from(home_str)
        .join(".kubemetal")
        .join("airgap");

    let mut targets: Vec<(String, String, String, String)> = STATIC_AIRGAP_TARGETS
        .iter()
        .map(|(c, n, v, p)| (c.to_string(), n.to_string(), v.to_string(), p.to_string()))
        .collect();

    targets.push((
        "K8s Manifest".into(),
        "KubeMetal Stack".into(),
        "rendered".into(),
        AIRGAP_STACK_MANIFEST.into(),
    ));

    // 매니페스트 유래 이미지를 덧붙인다. 번들에 동봉된 매니페스트를 먼저 보고(설치 대상과
    // 정확히 일치), 없으면 앱에 동봉된 리소스를 본다.
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let manifest_dir = airgap_manifest_dir(&airgap_dir, &resource_dir);

    for image in images_from_manifests(&manifest_dir) {
        let version = image.rsplit(':').next().unwrap_or("latest").to_string();
        let name = image.rsplit('/').next().unwrap_or(&image).to_string();
        let rel_path = image_archive_name(&image);
        if targets.iter().any(|(_, _, _, p)| *p == rel_path) {
            continue;
        }
        targets.push(("Container Image".into(), name, version, rel_path));
    }

    let mut assets = Vec::new();
    let mut downloaded_count = 0;
    let mut total_size_mb = 0.0;

    for (cat, name, ver, rel_path) in &targets {
        let full_path = airgap_dir.join(rel_path);
        // .tar.gz 우선 확인, 없으면 비압축 .tar 폴백 확인
        let target_file = if full_path.exists() {
            Some(full_path)
        } else {
            let fallback_path = airgap_dir.join(rel_path.trim_end_matches(".gz"));
            if fallback_path.exists() {
                Some(fallback_path)
            } else {
                None
            }
        };

        // 파일 존재만으로 "보유"로 세지 않는다 — 크기 하한을 못 넘기면 손상으로 분류하고
        // 보유 수·총 용량에서도 제외한다(부분 수신 파일을 완료로 보고하지 않기 위함).
        let (exists, corrupt, size_mb, size_bytes) = match target_file {
            Some(p) => {
                let bytes = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let mb = (bytes as f64) / 1024.0 / 1024.0;
                if bytes >= MIN_VALID_ASSET_BYTES {
                    downloaded_count += 1;
                    total_size_mb += mb;
                    (true, false, (mb * 100.0).round() / 100.0, bytes)
                } else {
                    (false, true, (mb * 100.0).round() / 100.0, bytes)
                }
            }
            None => (false, false, 0.0, 0),
        };

        assets.push(AirgapAssetItem {
            category: cat.clone(),
            name: name.clone(),
            version: ver.clone(),
            file_name: rel_path.clone(),
            exists,
            size_mb,
            size_bytes,
            corrupt,
        });
    }

    let total_assets_count = assets.len();

    Ok(AirgapStatusReport {
        airgap_dir: airgap_dir.to_string_lossy().to_string(),
        total_assets_count,
        downloaded_count,
        total_size_mb: (total_size_mb * 100.0).round() / 100.0,
        assets,
    })
}

/// Air-Gap 스크립트는 `bundle.resources`로 동봉된다. 상대경로(`scripts/airgap/...`)는
/// `.app` 실행 시 CWD가 프로젝트 루트가 아니므로 항상 실패한다 — resource_dir 기준으로
/// 해석해야 dev/번들 양쪽에서 동작한다(D5·`resolve_bundled_resource`와 동일 규약).
/// The two air-gap scripts the app runs, each with what a cut run of it is told as.
#[derive(Debug, Clone, Copy)]
enum AirgapRun {
    Download,
    Install,
}

impl AirgapRun {
    /// `(script, label, op, limit)`.
    fn parts(self) -> (&'static str, &'static str, Op, Duration) {
        match self {
            Self::Download => (
                "scripts/airgap/download_airgap_bundle.sh",
                "Air-Gap bundle download",
                Op::AirgapDownload,
                AIRGAP_DOWNLOAD_LIMIT,
            ),
            Self::Install => (
                "scripts/airgap/install_from_airgap.sh",
                "Air-Gap offline install",
                Op::AirgapInstall,
                AIRGAP_INSTALL_LIMIT,
            ),
        }
    }
}

async fn run_airgap_script(app: &tauri::AppHandle, which: AirgapRun) -> Result<String, String> {
    let (relative, label, ..) = which.parts();
    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    let script_path = resolve_bundled_resource(&resource_dir, relative);
    if !script_path.is_file() {
        return Err(format!(
            "{label} script not found: {}",
            script_path.display()
        ));
    }

    let mut bash = external_command("bash")?;
    bash.env("KUBEMETAL_COLIMA_PROFILE", colima_profile()?)
        .env("DOCKER_CONTEXT", colima_context())
        .arg(&script_path);
    airgap_script(bash, which).await
}

async fn airgap_script(bash: tokio::process::Command, which: AirgapRun) -> Result<String, String> {
    let (_, label, op, limit) = which.parts();
    airgap_output(bash, op, label, limit).await
}

async fn airgap_output(
    bash: tokio::process::Command,
    op: Op,
    label: &str,
    limit: Duration,
) -> Result<String, String> {
    let output = run(bash, None, limit).await.map_err(|e| {
        let context = colima_context();
        // What the script changes: the releases it installs, or only its own files.
        let check = match op {
            // helm 3 lists no pending release by default, and helm 4 has no `--all`.
            Op::AirgapInstall => shell_command(
                "helm",
                &[
                    "list",
                    "-A",
                    "--deployed",
                    "--failed",
                    "--pending",
                    "--kube-context",
                    context,
                ],
            ),
            _ => String::new(),
        };
        let error = run_error(
            e,
            &format!("{label} script execution failed"),
            op,
            context,
            &check,
        );
        match op {
            // The install's releases are in kagent's namespace; which one is pending, the list
            // says.
            Op::AirgapInstall => with_recovery(error, "RELEASE", KAGENT_NAMESPACE, context),
            _ => error,
        }
    })?;

    if !output.status.success() {
        return Err(format!(
            "{label} failed: {}",
            full_error(&String::from_utf8_lossy(&output.stderr))
        ));
    }

    // 스크립트가 실제로 출력한 마지막 줄을 그대로 돌려준다(성공 문구를 지어내지 않는다).
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(redacted(
        stdout
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("(no output)")
            .trim(),
    ))
}

#[tauri::command]
pub async fn trigger_airgap_download(app: tauri::AppHandle) -> Result<String, String> {
    run_airgap_script(&app, AirgapRun::Download).await
}

#[tauri::command]
pub async fn trigger_airgap_install(app: tauri::AppHandle) -> Result<String, String> {
    run_airgap_script(&app, AirgapRun::Install).await
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct AirgapLatestVersionReport {
    pub name: String,
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
}

#[tauri::command]
pub async fn check_latest_airgap_versions() -> Result<Vec<AirgapLatestVersionReport>, String> {
    /// `v1.28.2+k3s1` → `1.28.2`. 업스트림 태그의 접두 v와 빌드 메타데이터를 걷어내
    /// 보유 버전과 같은 축으로 맞춘다(이 정규화 없이는 k3s가 상시 "업데이트 있음"이 된다).
    fn normalize(tag: &str) -> String {
        tag.trim()
            .trim_start_matches('v')
            .split('+')
            .next()
            .unwrap_or("")
            .to_string()
    }

    // 조회에 실패하면 "최신"이라고 단정하지 않고 실패 사실을 그대로 표시한다.
    const UNKNOWN: &str = "lookup failed";

    let check_repo = |owner: &'static str, repo: &'static str, cur_ver: &'static str| async move {
        let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
        if let Ok(mut cmd) = external_command("curl") {
            cmd.args(["-sS", "-m", "6", "-H", "User-Agent: KubeMetal", &url]);
            if let Ok(out) = cmd.output().await {
                if out.status.success() {
                    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                        if let Some(tag) = json["tag_name"].as_str() {
                            let latest = normalize(tag);
                            let has_update = !latest.is_empty() && latest != normalize(cur_ver);
                            return (latest, has_update);
                        }
                    }
                }
            }
        }
        (UNKNOWN.to_string(), false)
    };

    let with_v = |ver: String| {
        if ver == UNKNOWN {
            ver
        } else {
            format!("v{ver}")
        }
    };

    let (kagent_latest, kagent_up) = check_repo("kagent-dev", "kagent", "0.9.12").await;
    let (k3s_latest, k3s_up) = check_repo("k3s-io", "k3s", "1.28.2").await;
    let (kubescape_latest, ks_up) = check_repo("kubescape", "kubescape", "3.0.0").await;

    Ok(vec![
        AirgapLatestVersionReport {
            name: "kagent Helm & Controller".into(),
            current_version: "0.9.12".into(),
            latest_version: kagent_latest,
            has_update: kagent_up,
        },
        AirgapLatestVersionReport {
            name: "K3s Kubernetes Engine".into(),
            current_version: "v1.28.2".into(),
            latest_version: with_v(k3s_latest),
            has_update: k3s_up,
        },
        AirgapLatestVersionReport {
            name: "Kubescape Security CLI".into(),
            current_version: "v3.0.0".into(),
            latest_version: with_v(kubescape_latest),
            has_update: ks_up,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_k8s_dir() -> std::path::PathBuf {
        // 테스트 cwd는 src-tauri/ — 매니페스트는 리포 루트 아래에 있다.
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root")
            .join("scripts/k8s")
    }

    #[test]
    fn k3s_listen_port_source_parses_and_is_unprivileged() {
        let port = k3s_listen_port();
        assert!((1024..65535).contains(&port), "port {port} out of range");
    }

    #[test]
    fn makefile_and_start_cluster_share_the_k3s_port_source() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root");
        let makefile = std::fs::read_to_string(root.join("Makefile")).expect("Makefile");
        let up = makefile
            .split("\ncluster-up:")
            .nth(1)
            .and_then(|r| r.lines().nth(1))
            .expect("cluster-up recipe");
        assert!(up.contains("--k3s-listen-port $(K3S_LISTEN_PORT)"), "{up}");
        assert!(makefile.contains("cat scripts/colima-k3s-port.txt"));
        let src = include_str!("colima.rs")
            .split_whitespace()
            .collect::<String>();
        let start = src
            .split("asyncfnstart_cluster")
            .nth(1)
            .expect("start_cluster");
        assert!(start.contains("\"--k3s-listen-port\",&k3s_listen_port().to_string()"));
    }

    #[test]
    fn absent_dedicated_profile_never_uses_another_profiles_json() {
        assert!(read_colima_status(false, br#"{"kubernetes":true}"#, b"").is_err());
        assert!(read_colima_status(false, b"", b"").is_err());
        assert!(read_colima_status(true, b"", b"").is_err());
        assert!(
            read_colima_status(true, br#"{"kubernetes":true}"#, b"")
                .ok()
                .unwrap()
                .kubernetes
        );
    }

    #[test]
    fn image_archive_name_matches_downloader_convention() {
        // 다운로더의 `echo "$img" | tr '/:' '_'`와 동일해야 한다.
        assert_eq!(
            image_archive_name("ghcr.io/mlflow/mlflow:v3.14.0"),
            "images/ghcr.io_mlflow_mlflow_v3.14.0.tar.gz"
        );
        assert_eq!(
            image_archive_name("nginx:alpine"),
            "images/nginx_alpine.tar.gz"
        );
    }

    #[test]
    fn images_from_manifests_reads_real_manifests() {
        let images = images_from_manifests(&repo_k8s_dir());
        assert!(
            !images.is_empty(),
            "read zero images from scripts/k8s — parsing is broken"
        );
        // 태그 없는 항목은 폐쇄망에서 latest를 끌어오므로 있으면 안 된다.
        for image in &images {
            assert!(
                image.contains(':'),
                "{image}: no tag — cannot reproduce in an air-gapped environment"
            );
        }
    }

    /// kustomize sorts keys, so a container with no `args`/`command`/`env` renders as
    /// `- image:` in the bundle's stack file (#352).
    #[test]
    fn images_from_manifests_reads_image_as_first_list_key() {
        let dir = std::env::temp_dir().join(format!("km-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("kubemetal-stack.yaml"),
            "      containers:\n      - image: example.invalid/a:1\n        name: a\n",
        )
        .expect("write fixture");
        let images = images_from_manifests(&dir);
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert_eq!(images, ["example.invalid/a:1"]);
    }

    #[test]
    fn airgap_images_come_from_the_app_until_the_bundle_has_a_rendered_stack() {
        let root = std::env::temp_dir().join(format!("km-airgap-dir-{}", std::process::id()));
        let (bundle, app) = (root.join("bundle"), root.join("app"));
        let packaged = app.join("_up_/scripts/k8s");
        std::fs::create_dir_all(bundle.join("manifests")).unwrap();
        std::fs::create_dir_all(&packaged).unwrap();
        std::fs::write(packaged.join("kustomization.yaml"), "resources: []\n").unwrap();
        std::fs::write(packaged.join("app.yaml"), "image: example.invalid/app:1\n").unwrap();
        let images = || images_from_manifests(&airgap_manifest_dir(&bundle, &app));

        // After a failed render: the directory exists but is empty.
        assert_eq!(images(), ["example.invalid/app:1"]);
        // A bundle from before #352.
        let old = bundle.join("manifests/mlflow-deployment.yaml");
        std::fs::write(&old, "image: example.invalid/old:1\n").unwrap();
        assert_eq!(images(), ["example.invalid/app:1"]);
        std::fs::remove_file(&old).unwrap();

        std::fs::write(
            bundle.join(AIRGAP_STACK_MANIFEST),
            "image: example.invalid/stack:1\n",
        )
        .unwrap();
        assert_eq!(images(), ["example.invalid/stack:1"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn airgap_stack_manifest_matches_the_scripts() {
        let lib = include_str!("../../../scripts/airgap/lib.sh");
        assert!(lib.contains(&format!(
            "BUNDLE_STACK_MANIFEST=\"{AIRGAP_STACK_MANIFEST}\""
        )));
    }

    fn repo_images_helm_txt() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("repo root")
            .join("scripts/airgap/images-helm.txt")
    }

    /// `scripts/airgap/images-helm.txt`의 파싱 규칙(줄 끝 `#` 주석 제거 + 모든 공백 제거)은
    /// `scripts/airgap/lib.sh`의 `read_image_list`와 같아야 한다.
    fn images_helm_txt_entries() -> Vec<String> {
        let text = std::fs::read_to_string(repo_images_helm_txt()).expect("read images-helm.txt");
        text.lines()
            .map(|line| {
                let mut s = line.split('#').next().unwrap_or("").to_string();
                s.retain(|c| !c.is_whitespace());
                s
            })
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// `images-helm.txt`는 폐쇄망 번들의 비매니페스트 이미지에 대한 단일 출처지만, 그 파일을
    /// 읽는 것은 셸 스크립트 둘(수집·검증)뿐이고 여기 `STATIC_AIRGAP_TARGETS`는 같은 사실을
    /// 따로 들고 있다. 상태 조회를 런타임 파일 존재에 묶지 않으려는 의도적 중복이므로,
    /// CLAUDE.md가 요구하는 "파생할 수 없으면 어긋남에 실패하는 테스트"를 대신 둔다.
    /// 이 테스트가 깨지면 한쪽만 버전을 올렸다는 뜻이다(D23이 mlflow·seaweedfs로 겪은 그 실패).
    #[test]
    fn static_airgap_targets_match_images_helm_txt() {
        let mut expected: Vec<String> = images_helm_txt_entries()
            .iter()
            .map(|image| image_archive_name(image))
            .collect();
        expected.sort();

        let mut actual: Vec<String> = STATIC_AIRGAP_TARGETS
            .iter()
            .filter(|(category, ..)| *category == "Container Image")
            .map(|(.., path)| (*path).to_string())
            .collect();
        actual.sort();

        assert_eq!(
            expected, actual,
            "images-helm.txt and STATIC_AIRGAP_TARGETS diverged — if only one side is \
             updated, the bundle gets the new version while the Air-Gap status screen \
             looks for the old one"
        );
    }

    /// 이 테스트가 깨지면 `imagePullPolicy` 같은 유사 키를 이미지로 잘못 읽고 있다는 뜻이다.
    #[test]
    fn images_from_manifests_ignores_pull_policy_lines() {
        let images = images_from_manifests(&repo_k8s_dir());
        for image in &images {
            assert!(
                !image.contains("Always") && !image.contains("IfNotPresent"),
                "{image}: read an imagePullPolicy value as an image"
            );
        }
    }

    #[test]
    fn clamp_vm_resources_surfaces_sysinfo_init_failure() {
        let err = clamp_vm_resources_with(6, 12, Err(sysinfo::Error::Unsupported))
            .expect_err("sysinfo failure must not silently fall into the 0..=23GB tier (D4/D22)");
        assert!(err.contains("Failed to inspect host resources for VM sizing"));
    }

    #[test]
    fn failed_or_unreadable_deploy_probe_is_an_error_not_an_empty_stack() {
        let err = stack_from_kubectl(false, b"", b"connection refused\n").unwrap_err();
        assert!(err.contains("connection refused"));
        assert!(stack_from_kubectl(true, b"not json", b"").is_err());
        assert!(stack_from_kubectl(true, b"{}", b"").is_err());
        let empty = stack_from_kubectl(true, br#"{"items":[]}"#, b"").unwrap();
        assert!(!empty.stack_provisioned);
    }

    #[test]
    fn parse_stack_deployments_distinguishes_unprovisioned_progressing_ready_and_exceeded() {
        let empty = parse_stack_deployments(&serde_json::json!({"items": []}));
        assert_eq!(
            empty,
            StackDeployments {
                mlflow_ready: false,
                seaweedfs_ready: false,
                artifact_store_wired: false,
                mlflow_progressing: false,
                seaweedfs_progressing: false,
                stack_provisioned: false,
            }
        );

        let starting = parse_stack_deployments(&serde_json::json!({
            "items": [
                {
                    "metadata": { "name": "mlflow" },
                    "spec": { "template": { "spec": { "containers": [{ "env": [{ "name": "MLFLOW_S3_ENDPOINT_URL", "value": "http://seaweedfs:8333" }] }] } } },
                    "status": {
                        "availableReplicas": 0,
                        "conditions": [{ "type": "Progressing", "status": "True", "reason": "ReplicaSetUpdated" }]
                    }
                },
                {
                    "metadata": { "name": "seaweedfs" },
                    "status": {
                        "availableReplicas": 0,
                        "conditions": [{ "type": "Progressing", "status": "True", "reason": "NewReplicaSetCreated" }]
                    }
                }
            ]
        }));
        assert!(starting.stack_provisioned);
        assert!(starting.artifact_store_wired);
        assert!(starting.mlflow_progressing && starting.seaweedfs_progressing);
        assert!(!starting.mlflow_ready && !starting.seaweedfs_ready);

        // Rollout complete (`NewReplicaSetAvailable`) and deadline exceeded (`False`) are not progressing.
        let settled = parse_stack_deployments(&serde_json::json!({
            "items": [
                {
                    "metadata": { "name": "mlflow" },
                    "status": {
                        "availableReplicas": 1,
                        "conditions": [{ "type": "Progressing", "status": "True", "reason": "NewReplicaSetAvailable" }]
                    }
                },
                {
                    "metadata": { "name": "seaweedfs" },
                    "status": {
                        "availableReplicas": 0,
                        "conditions": [{ "type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded" }]
                    }
                }
            ]
        }));
        assert!(settled.stack_provisioned);
        assert!(settled.mlflow_ready);
        assert!(!settled.mlflow_progressing);
        assert!(!settled.seaweedfs_ready);
        assert!(!settled.seaweedfs_progressing);
    }

    #[test]
    fn only_a_confirmed_not_running_colima_classifies_as_stopped() {
        use crate::services::health_classification::{classify_colima, HealthState};

        let classify = |success: bool, stdout: &[u8], stderr: &[u8]| {
            let status =
                read_colima_status(success, stdout, stderr).expect_err("not observed as running");
            classify_colima(Some(&status), None, None, None)
        };
        let stopped = classify(
            false,
            b"",
            br#"time="t" level=fatal msg="colima [profile=kubemetal] is not running""#,
        );
        assert_eq!(stopped.status, HealthState::Stopped);
        assert_eq!(stopped.cause_code.as_deref(), Some("colima_stopped"));

        for (success, stdout, stderr) in [
            (
                false,
                "",
                "level=fatal msg=\"error retrieving current runtime\"",
            ),
            (false, "", ""),
            (false, "", "Cannot connect: docker daemon is not running"),
            (true, "not json", ""),
            (true, "", ""),
        ] {
            let h = classify(success, stdout.as_bytes(), stderr.as_bytes());
            assert_eq!(h.status, HealthState::Failed, "{success} {stdout} {stderr}");
            assert_eq!(h.cause_code.as_deref(), Some("probe_failed"));
        }
    }

    /// #374: 실제로 보내는 인자의 `-n` 값을, 저장된 대상이 `target`일 때 읽는다.
    fn queried_namespace(target: Option<crate::services::deploy_target::DeployTarget>) -> String {
        use crate::services::deploy_target::{
            clear_active, set_active, DeployTarget, ACTIVE_TARGET_TEST_LOCK,
        };
        let _guard = ACTIVE_TARGET_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &target {
            Some(target) => set_active(target),
            None => clear_active(),
        }
        let args = stack_query_args();
        set_active(&DeployTarget::for_context(colima_context()));

        assert_eq!(args[..2], ["--context", colima_context()]);
        assert_eq!(args[4], "-n");
        args[5].clone()
    }

    #[test]
    fn stack_query_ignores_a_saved_external_target() {
        let external = crate::services::deploy_target::DeployTarget::for_context("some-external");
        assert_eq!(queried_namespace(Some(external)), "default");
    }

    #[test]
    fn stack_query_follows_the_colima_targets_custom_namespace() {
        let mut custom =
            crate::services::deploy_target::DeployTarget::for_context(colima_context());
        custom.namespace = "team-ml".into();
        assert_eq!(queried_namespace(Some(custom)), "team-ml");
    }

    #[test]
    fn stack_query_without_a_saved_target_uses_default() {
        assert_eq!(queried_namespace(None), "default");
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use crate::services::bounded::tests::{cut_body, StandIn, HANG};
    use crate::test_wait::HANG_LIMIT;

    #[tokio::test]
    async fn a_cluster_that_does_not_answer_leaves_the_stack_unobserved() {
        let stand = StandIn::new(HANG);
        let probed = stand
            .cut(|limit| {
                let kubectl = stand.kubectl();
                async move { probe_stack(&kubectl, limit).await }
            })
            .await;
        let (stack, why) = probed.unwrap();
        assert_eq!(stack, StackDeployments::default());
        let body = cut_body(&why.expect("a cut probe is not \"not deployed\""));
        assert_eq!(body["op"], "read");
        assert!(body["check"].as_str().unwrap().contains("get deploy -n "));
        let slow = StandIn::new("sleep 0.3\necho '{\"items\":[]}'");
        let probed = probe_stack(&slow.kubectl(), HANG_LIMIT).await.unwrap();
        assert_eq!(probed.1, None);
    }

    #[tokio::test]
    async fn the_context_list_is_cut_too() {
        let stand = StandIn::new(HANG);
        let listed = stand
            .cut(|limit| {
                let kubectl = stand.kubectl();
                async move { list_contexts(&kubectl, limit).await }
            })
            .await;
        assert_eq!(cut_body(&listed.unwrap_err())["op"], "contexts");
        let slow = StandIn::new("sleep 0.3\necho a\necho b");
        let listed = list_contexts(&slow.kubectl(), HANG_LIMIT).await;
        assert_eq!(listed, Ok(vec!["a".into(), "b".into()]));
    }

    /// #412: one read serves every screen, so a `colima status` that never ends would stop
    /// all further reads. It is cut and reported as not read.
    #[tokio::test]
    async fn a_colima_status_that_does_not_answer_is_unknown() {
        static NONE_FAILED: VmFailure = std::sync::Mutex::new(None);
        use crate::services::bounded::tests::StandIn;
        use crate::test_wait::HANG_LIMIT;
        let stand = StandIn::new("exec sleep 300");
        let colima = crate::services::process::external_command_at(&stand.0.join("kubectl"), None);
        let status = tokio::time::timeout(
            HANG_LIMIT,
            cluster_status(colima, Duration::from_millis(200), None, 0, &NONE_FAILED),
        );
        let status = status.await.expect("never returned").expect("status");
        assert!(!status.is_running);
        // D31: a code the screen translates, not a sentence.
        let why = status.status_probe_error.expect("not read");
        let body = crate::services::bounded::tests::cut_body(&why);
        assert_eq!(body["op"], "colima_status");
        assert!(body["check"]
            .as_str()
            .unwrap()
            .starts_with("colima status --profile "));
    }

    /// A stand-in `colima` or script: `$DIR` in `script` is the stand-in's directory.
    fn stand_in(
        script: &str,
    ) -> (
        crate::services::bounded::tests::StandIn,
        tokio::process::Command,
    ) {
        let stand = crate::services::bounded::tests::StandIn::new(script);
        let command = crate::services::process::external_command_at(&stand.0.join("kubectl"), None);
        (stand, command)
    }

    /// A lifecycle record of the test's own, never the user's.
    fn record_in(stand: &crate::services::bounded::tests::StandIn) -> std::path::PathBuf {
        stand.0.join("run/colima-test.json")
    }

    const SECRET_STDERR: &str = "echo \"level=fatal msg=\\\"$HOME/x token=Zq1Zq2\\\"\" >&2\nexit 1";

    fn assert_redacted(error: &str) {
        assert!(error.contains("level=fatal"), "{error}");
        assert!(!error.contains("Zq1"), "{error}");
        assert!(!error.contains(&std::env::var("HOME").unwrap()), "{error}");
    }

    const VM: [(VmChange, &str, u64); 2] = [
        // A first start downloads a VM image and k3s.
        (VmChange::Start, "colima_start", 600),
        (VmChange::Stop, "colima_stop", 180),
    ];

    /// #412: a VM change that does not answer is reported, not ended, in a process group of its
    /// own and into no pipe that quitting the app would break, and keeps the lifecycle guard
    /// until it ends.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_vm_change_without_an_answer_runs_on_and_keeps_its_guard() {
        use crate::services::bounded::tests::cut_body;
        use crate::services::lifecycle_guard::TEST_LOCK;
        use crate::test_wait::eventually;
        let _one_at_a_time = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (change, op, least) in VM {
            let (stand, colima) = stand_in(
                "[ -p /dev/stderr ] && echo > \"$DIR/pipe\"\n\
                 ps -o pgid= -p $$ | tr -d ' ' > \"$DIR/pgid\"\necho $$ > \"$DIR/pid\"\n\
                 while [ -d \"$DIR\" ] && [ ! -f \"$DIR/go\" ]; do sleep 0.05; done\n\
                 echo late >&2\necho > \"$DIR/finished\"",
            );
            tokio::time::pause();
            static FAILED: VmFailure = std::sync::Mutex::new(None);
            let error = change_vm(colima, change, &record_in(&stand), &FAILED)
                .await
                .unwrap_err();
            tokio::time::resume();
            let body = cut_body(&error);
            assert_eq!(body["op"], op);
            assert!(body["seconds"].as_u64().unwrap() >= least, "{body}");
            let (pid, pgid) = eventually("the stand-in runs", || {
                Some((stand.pid("pid")?, stand.pid("pgid")?))
            })
            .await;
            assert!(crate::services::process::pid_is_alive(pid), "left running");
            assert_eq!(pgid, pid, "a group of its own");
            for next in [Operation::StartCluster, Operation::StopCluster] {
                assert!(
                    lifecycle_guard::acquire(next, &record_in(&stand)).is_err(),
                    "guard released"
                );
            }
            std::fs::write(stand.0.join("go"), "").unwrap();
            eventually("colima finishes and the guard is released", || {
                let free =
                    lifecycle_guard::acquire(Operation::StopCluster, &record_in(&stand)).is_ok();
                (stand.0.join("finished").exists() && free).then_some(())
            })
            .await;
            assert!(!stand.0.join("pipe").exists(), "wrote into a pipe");
        }
    }

    /// #412 D1, seen in the app: quit during a start, reopen, Start again, and two `colima
    /// start` ran. The one an earlier run left is on record until it ends.
    #[test]
    #[allow(clippy::await_holding_lock)]
    fn a_start_left_by_an_earlier_app_run_refuses_the_next_and_is_shown() {
        use crate::services::lifecycle_guard::TEST_LOCK;
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let _one_at_a_time = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let (stand, colima) =
            stand_in("echo $$ > \"$DIR/pid\"\nwhile [ -d \"$DIR\" ]; do sleep 0.05; done");
        let record = record_in(&stand);
        let first = runtime();
        first.block_on(async {
            tokio::time::pause();
            assert!(change_vm(colima, VmChange::Start, &record, &FAILED)
                .await
                .is_err());
        });
        // The app is gone: with it everything it held in memory.
        drop(first);
        let pid = crate::test_wait::wait_for("the stand-in runs", || stand.pid("pid"));

        let second = runtime();
        let (other, again) = stand_in("echo > \"$DIR/ran\"");
        for change in [VmChange::Start, VmChange::Stop] {
            let mut again = tokio::process::Command::new(again.as_std().get_program());
            again.arg("start");
            let refused = second.block_on(change_vm(again, change, &record, &FAILED));
            assert_eq!(refused, Err("colima_busy:start_cluster".into()));
        }
        assert!(!other.0.join("ran").exists(), "a second colima ran");
        let (_status, stopped) = stand_in("echo 'colima is not running' >&2\nexit 1");
        let status = second
            .block_on(cluster_status(
                stopped,
                crate::test_wait::HANG_LIMIT,
                Some(&record),
                0,
                &FAILED,
            ))
            .unwrap();
        assert_eq!(status.vm_change_running.as_deref(), Some("start_cluster"));
        assert_eq!(status.vm_change_overdue_pid, None, "not yet");
        // Past the wait for a start, the screen is told which process it is.
        let later = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 901;
        let (_status, stopped) = stand_in("echo 'colima is not running' >&2\nexit 1");
        let status = second
            .block_on(cluster_status(
                stopped,
                crate::test_wait::HANG_LIMIT,
                Some(&record),
                later,
                &FAILED,
            ))
            .unwrap();
        assert_eq!(status.vm_change_overdue_pid, Some(pid));

        // SAFETY: the stand-in's own shell.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        // It is still this process's child, which the app that is gone would not be there to
        // reap: launchd would. Left to tokio it is reaped only when another child exits.
        // SAFETY: as above; already reaped is an error that changes nothing.
        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), 0) };
        crate::test_wait::wait_for("the next change is allowed", || {
            second
                .block_on(change_vm(
                    tokio::process::Command::new("/usr/bin/true"),
                    VmChange::Stop,
                    &record,
                    &FAILED,
                ))
                .ok()
        });
    }

    /// Quitting drops the runtime with everything on it; the VM change goes on.
    #[test]
    fn a_vm_change_outlives_the_runtime_that_started_it() {
        let (stand, colima) =
            stand_in("echo $$ > \"$DIR/pid\"\nwhile [ -d \"$DIR\" ]; do sleep 0.05; done");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let waited = runtime.block_on(run_uncut(
            colima,
            Duration::from_secs(2),
            (),
            |_, _| {},
            |_| {},
        ));
        assert!(matches!(waited, Err(RunError::TimedOut { .. })));
        drop(runtime);
        let pid = crate::test_wait::wait_for("the stand-in runs", || stand.pid("pid"));
        std::thread::sleep(Duration::from_millis(200));
        let alive = crate::services::process::pid_is_alive(pid);
        // SAFETY: the stand-in's own shell.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert!(alive, "ended with the runtime");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_vm_change_releases_its_guard_and_redacts_what_colima_said() {
        use crate::services::lifecycle_guard::TEST_LOCK;
        let _one_at_a_time = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let (stand, colima) = stand_in(SECRET_STDERR);
        let record = record_in(&stand);
        let error = change_vm(colima, VmChange::Stop, &record, &FAILED)
            .await
            .unwrap_err();
        assert_redacted(&error);
        // Told to the one who asked, it is not kept for the status.
        assert_eq!(*FAILED.lock().unwrap(), None);
        let (_stand, colima) = stand_in("exit 0");
        assert_eq!(
            change_vm(colima, VmChange::Stop, &record, &FAILED).await,
            Ok(())
        );
    }

    /// #412: the screen said "still running", so what became of it is kept, redacted, for the
    /// status to show, until the next start or stop. A second one meanwhile is refused with a
    /// code, not a failure sentence.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_failure_after_the_wait_is_shown_with_the_status_until_the_next_change() {
        use crate::services::lifecycle_guard::TEST_LOCK;
        use crate::test_wait::eventually;
        let _one_at_a_time = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let (stand, colima) = stand_in(&format!(
            "while [ -d \"$DIR\" ] && [ ! -f \"$DIR/go\" ]; do sleep 0.05; done\n{SECRET_STDERR}"
        ));
        tokio::time::pause();
        assert!(
            change_vm(colima, VmChange::Start, &record_in(&stand), &FAILED)
                .await
                .is_err()
        );
        tokio::time::resume();
        let (_other, again) = stand_in("exit 0");
        assert_eq!(
            change_vm(again, VmChange::Start, &record_in(&stand), &FAILED).await,
            Err("colima_busy:start_cluster".into())
        );
        std::fs::write(stand.0.join("go"), "").unwrap();
        let why = eventually("the failure is kept", || FAILED.lock().unwrap().clone()).await;
        assert!(why.starts_with("colima start: "), "{why}");
        assert_redacted(&why);
        let (_status, colima) = stand_in("echo 'colima is not running' >&2\nexit 1");
        let status = cluster_status(colima, crate::test_wait::HANG_LIMIT, None, 0, &FAILED)
            .await
            .unwrap();
        assert_eq!(status.vm_change_error, Some(why));
        eventually("the guard is released", || {
            lifecycle_guard::acquire(Operation::StopCluster, &record_in(&stand))
                .ok()
                .map(drop)
        })
        .await;
        let (_stand, colima) = stand_in("exit 0");
        assert_eq!(
            change_vm(colima, VmChange::Stop, &record_in(&stand), &FAILED).await,
            Ok(())
        );
        assert_eq!(*FAILED.lock().unwrap(), None);
    }

    /// #419: the reason of a late failure is about a VM that did not come up, or did not go
    /// down. It goes once the VM is observed there, whoever brought it there.
    #[tokio::test]
    async fn a_late_failure_is_dropped_once_the_vm_is_seen_where_it_was_meant_to_be() {
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        // A VM that is up without K3s is not what `colima start` was asked for.
        const NO_K3S: &str = "echo '{\"kubernetes\":false}'";
        const STOPPED: &str = "echo 'colima is not running' >&2\nexit 1";
        const UNREAD: &str = "echo 'broken pipe' >&2\nexit 1";
        for (why, keeps, ends) in [
            ("colima start: no space", STOPPED, None),
            ("colima start: no k3s", NO_K3S, None),
            ("colima stop: timeout", NO_K3S, Some(STOPPED)),
        ] {
            *FAILED.lock().unwrap() = Some(why.into());
            let seen = [(keeps, true), (UNREAD, true)].into_iter().chain(
                ends.into_iter()
                    .flat_map(|ends| [(ends, false), (keeps, false)]),
            );
            for (script, shown) in seen {
                let (_stand, colima) = stand_in(script);
                let status = cluster_status(colima, crate::test_wait::HANG_LIMIT, None, 0, &FAILED);
                let kept = status.await.unwrap().vm_change_error;
                assert_eq!(kept.as_deref(), shown.then_some(why), "{why}: {script}");
            }
        }
    }

    /// What counts as reached: for a start, a VM that runs with the K3s that was asked for.
    #[test]
    fn a_start_is_made_only_with_k3s_and_a_stop_only_with_the_vm_down() {
        let status = |is_running, kubernetes_active, unread: Option<&str>| ClusterStatus {
            is_running,
            kubernetes_active,
            ..not_running_status(unread.map(String::from))
        };
        for (running, k3s, unread, started, stopped) in [
            (true, true, None, true, false),
            (true, false, None, false, false),
            (false, false, None, false, true),
            (false, false, Some("no answer"), false, false),
        ] {
            let seen = status(running, k3s, unread);
            let case = format!("running={running} k3s={k3s} unread={unread:?}");
            assert_eq!(made("colima start: x", &seen), started, "{case}");
            assert_eq!(made("colima stop: x", &seen), stopped, "{case}");
        }
    }

    /// A failure that arrives while `colima status` answers is newer than that answer.
    #[tokio::test]
    async fn a_failure_during_the_status_read_is_kept() {
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let (stand, colima) = stand_in(
            "echo > \"$DIR/asked\"\nwhile [ -d \"$DIR\" ] && [ ! -f \"$DIR/go\" ]; do sleep 0.05; done\n\
             echo 'colima is not running' >&2\nexit 1",
        );
        let read = cluster_status(colima, crate::test_wait::HANG_LIMIT, None, 0, &FAILED);
        let fail = async {
            crate::test_wait::eventually("status is asked", || {
                stand.0.join("asked").exists().then_some(())
            })
            .await;
            *FAILED.lock().unwrap() = Some("colima stop: late".into());
            std::fs::write(stand.0.join("go"), "").unwrap();
        };
        let (status, ()) = tokio::join!(read, fail);
        assert_eq!(
            status.unwrap().vm_change_error.as_deref(),
            Some("colima stop: late")
        );
    }

    /// #419: how long it has been running is said past the wait for that operation; a claim
    /// that no `colima` has taken over has no pid to show.
    #[tokio::test]
    async fn a_change_past_its_own_wait_says_how_long_it_has_run() {
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let child = crate::test_wait::ChildGuard(
            std::process::Command::new("sleep")
                .arg("300")
                .spawn()
                .unwrap(),
        );
        let pid = child.id();
        let started = crate::services::process::process_start_time(pid).expect("start time");
        let stopped = "echo 'colima is not running' >&2\nexit 1";
        for (operation, claim, age, overdue) in [
            ("stop_cluster", false, COLIMA_STOP_WAIT.as_secs() - 1, false),
            ("stop_cluster", false, COLIMA_STOP_WAIT.as_secs(), true),
            ("start_cluster", false, COLIMA_STOP_WAIT.as_secs(), false),
            (
                "start_cluster",
                false,
                COLIMA_START_WAIT.as_secs() + 60,
                true,
            ),
            (
                "start_cluster",
                true,
                COLIMA_START_WAIT.as_secs() + 60,
                false,
            ),
        ] {
            let (stand, colima) = stand_in(stopped);
            let record = record_in(&stand);
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            let text = format!(
                r#"{{"pid":{pid},"start_time":{started},"operation":"{operation}","claim":{claim}}}"#
            );
            std::fs::write(&record, text).unwrap();
            let status = cluster_status(
                colima,
                crate::test_wait::HANG_LIMIT,
                Some(&record),
                started + age,
                &FAILED,
            )
            .await
            .unwrap();
            let case = format!("{operation} claim={claim} age={age}");
            assert_eq!(
                status.vm_change_running.as_deref(),
                Some(operation),
                "{case}"
            );
            assert_eq!(
                status.vm_change_overdue_pid,
                overdue.then_some(pid),
                "{case}"
            );
            assert_eq!(
                status.vm_change_running_seconds,
                overdue.then_some(age),
                "{case}"
            );
        }
    }

    /// #419: a second app instance that is frozen inside the record lock must not take a worker
    /// thread with it.
    #[test]
    #[allow(clippy::await_holding_lock)]
    fn a_held_record_lock_refuses_after_a_limit_and_blocks_no_thread() {
        use crate::services::lifecycle_guard::TEST_LOCK;
        let _one_at_a_time = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static FAILED: VmFailure = std::sync::Mutex::new(None);
        let (stand, colima) = stand_in("echo > \"$DIR/ran\"");
        let record = record_in(&stand);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        let lock = std::fs::File::create(record.with_extension("lock")).unwrap();
        // SAFETY: the descriptor is open; it is closed when `lock` is dropped.
        assert_eq!(
            unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) },
            0
        );
        let (done, result) = std::sync::mpsc::channel();
        let path = record.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counted = ticks.clone();
                tokio::spawn(async move {
                    loop {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                });
                let result = change_vm(colima, VmChange::Start, &path, &FAILED).await;
                done.send((result, ticks.load(std::sync::atomic::Ordering::SeqCst)))
                    .ok();
            });
        });
        let (refused, ticks) = result
            .recv_timeout(crate::test_wait::HANG_LIMIT)
            .expect("waited for the lock without end");
        assert_eq!(
            refused,
            Err(format!("colima_record_busy:{}", record.display()))
        );
        assert!(ticks > 5, "the runtime stood still: {ticks} ticks");
        assert!(!stand.0.join("ran").exists(), "colima ran without a claim");
        drop(lock);
        // Neither the token nor the record is left behind.
        lifecycle_guard::acquire(Operation::StopCluster, &record).expect("free again");
    }

    /// Each air-gap run is told as itself. The install runs `helm` twice and applies the stack;
    /// the download fetches some GB.
    #[tokio::test]
    async fn each_airgap_run_has_its_own_code_and_limit() {
        use crate::services::bounded::tests::cut_body;
        use crate::services::bounded::{HELM_LIMIT, WRITE_LIMIT};
        for (which, op, script, least) in [
            (
                AirgapRun::Install,
                "airgap_install",
                "install_from_airgap.sh",
                2 * HELM_LIMIT + WRITE_LIMIT,
            ),
            // 5 GB at 250 KB/s.
            (
                AirgapRun::Download,
                "airgap_download",
                "download_airgap_bundle.sh",
                Duration::from_secs(20_000),
            ),
        ] {
            let (_stand, bash) = stand_in("exec sleep 300");
            tokio::time::pause();
            let error = airgap_script(bash, which).await.unwrap_err();
            tokio::time::resume();
            let body = cut_body(&error);
            assert_eq!(body["op"], op);
            assert!(
                body["seconds"].as_u64().unwrap() >= least.as_secs(),
                "{body}"
            );
            assert!(which.parts().0.ends_with(script), "{script}");
        }
    }

    /// #412: a script past its limit is ended with everything it started, and what it had got
    /// to is said.
    #[tokio::test]
    async fn an_airgap_script_past_its_limit_is_ended_and_says_how_far_it_got() {
        use crate::services::bounded::tests::{cut_body, StandIn, HANG};
        let stand = StandIn::new(&format!("echo '[1/3] load'\necho '[2/3] charts'\n{HANG}"));
        let error = stand
            .cut(|limit| {
                let bash =
                    crate::services::process::external_command_at(&stand.0.join("kubectl"), None);
                airgap_output(bash, Op::AirgapInstall, "Install", limit)
            })
            .await
            .unwrap_err();
        let body = cut_body(&error);
        assert_eq!(body["op"], "airgap_install");
        assert_eq!(body["reported"], "[2/3] charts");
        // helm 3 lists no pending release by default, and helm 4 has no `--all`.
        let check = body["check"].as_str().unwrap();
        assert!(
            check.starts_with("helm list -A --deployed --failed --pending "),
            "{body}"
        );
        let context = colima_context();
        for verb in ["uninstall", "rollback"] {
            assert_eq!(
                body[verb],
                format!("helm {verb} RELEASE -n kagent --kube-context {context}")
            );
        }
        assert_eq!(
            body["stack"],
            format!("kubectl --context {context} get deploy -A")
        );
    }

    #[tokio::test]
    async fn what_an_airgap_script_says_is_redacted() {
        let (_stand, bash) = stand_in(SECRET_STDERR);
        let error = airgap_script(bash, AirgapRun::Download).await.unwrap_err();
        assert!(
            error.starts_with("Air-Gap bundle download failed: "),
            "{error}"
        );
        assert_redacted(&error);
        let (_stand, bash) = stand_in("echo \"done in $HOME/x token=Zq1Zq2\"");
        let said = airgap_script(bash, AirgapRun::Download).await.unwrap();
        assert!(said.starts_with("done in "), "{said}");
        assert!(!said.contains("Zq1"), "{said}");
    }

    /// The body of `fn name` in this file, without whitespace.
    fn body(name: &str) -> String {
        let source = include_str!("colima.rs");
        let from = source.find(&format!("fn {name}(")).expect(name);
        let body = &source[from..];
        let body = &body[..body.find("\n}\n").expect("end of fn")];
        body.split_whitespace().collect()
    }

    /// The commands need the app and the real tools, so their wiring is read in the source.
    #[test]
    fn each_command_runs_what_it_is_named_for() {
        for (command, uses, never) in [
            ("start_cluster", "VmChange::Start,", "VmChange::Stop"),
            ("stop_cluster", "VmChange::Stop,", "VmChange::Start"),
            (
                "trigger_airgap_download",
                "AirgapRun::Download)",
                "AirgapRun::Install",
            ),
            (
                "trigger_airgap_install",
                "AirgapRun::Install)",
                "AirgapRun::Download",
            ),
        ] {
            let body = body(command);
            assert!(
                body.contains(uses) && !body.contains(never),
                "{command}: {body}"
            );
        }
        let status = body("get_cluster_status");
        assert!(
            status.contains("letrecord=lifecycle_record().ok();"),
            "{status}"
        );
        assert!(status.contains("record.as_deref(),now,"), "{status}");
        for command in ["start_cluster", "stop_cluster"] {
            assert!(body(command).contains("&lifecycle_record()?"), "{command}");
        }
    }

    /// Two profiles are two VMs: each has its own record, under the app's state directory.
    #[test]
    fn the_lifecycle_record_is_of_this_profile() {
        let record = lifecycle_record().expect("record path");
        let profile = colima_profile().expect("profile");
        assert!(
            record.ends_with(format!(".kubemetal/run/colima-{profile}.json")),
            "{}",
            record.display()
        );
    }
}
