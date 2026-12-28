use crate::commands::colima::app_vm_down;
use crate::services::bounded::{
    check_command, run, run_error, shown_error, Kubectl, Op, READ_LIMIT,
};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::commands::mlx::{
    venv_pip, venv_python, EnvSetupStatus, MlxRuntime, MlxState, ServingStatus,
};
use crate::commands::port_forward::target::{Endpoint, Reading};
use crate::services::process::{
    augmented_path, colima_command, colima_context, external_command, external_command_at,
    resolve_bundled_resource,
};

/// D70: where a runner was started to work. Both forwards led to the saved target then.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunnerTarget {
    prefect: Endpoint,
    mlflow: Endpoint,
}

impl RunnerTarget {
    /// The port is the verified forward's own, which can be a substitute one (D1).
    fn of(reading: &Reading) -> Result<Self, String> {
        Ok(Self {
            prefect: reading.endpoint("prefect")?,
            mlflow: reading.endpoint("mlflow")?,
        })
    }

    /// `host_runner.py` gets this as `PREFECT_API_URL`.
    fn prefect_api(&self) -> String {
        format!("{}/api", self.prefect.url)
    }
}

#[derive(Debug, Clone, Serialize, Default)]
#[cfg_attr(test, derive(specta::Type))]
pub struct FlowRunInfo {
    pub id: String,
    pub name: String,
    pub state_type: String,
    pub state_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct PrefectStatus {
    pub server_ready: bool,
    /// Why the server was not observed. When set, `server_ready: false` is no observation.
    pub server_probe_error: Option<String>,
    /// `None`: the import did not answer, so the environment may be there (D22).
    pub env_installed: Option<bool>,
    pub eval_env_installed: Option<bool>,
    pub runner_running: bool,
    pub runner_pid: Option<u32>,
    pub recent_runs: Vec<FlowRunInfo>,
    /// Why the runs were not read (D70), so that "no runs" is not shown in their place.
    pub recent_runs_refusal: Option<String>,
}

/// Phase 4b — `docs/05-mlops-research.md` Q2, D20. MLflow REST `runs/search`
/// (experiment "kubemetal-eval")를 평탄화한 결과. `run_id`가 같은 여러 행이 한 평가
/// run의 태스크별 메트릭들을 나타낸다.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct EvalMetric {
    pub run_id: String,
    pub task: String,
    pub metric: String,
    pub value: f64,
    pub timestamp_ms: i64,
}

#[derive(Default)]
pub struct PrefectState {
    pub env_setup: Mutex<EnvSetupStatus>,
    /// `setup_eval_env` 전용 진행 상태 — `env_setup`(prefect 자체 설치)과 동시 진행될 수
    /// 있으므로 별도 Mutex로 분리한다.
    pub eval_env_setup: Mutex<EnvSetupStatus>,
    pub runner_pid: Mutex<Option<u32>>,
    /// What the running runner was started with.
    pub(crate) runner_target: Mutex<Option<RunnerTarget>>,
    pub last_runner_error: Mutex<Option<String>>,
}

/// `curl`(기존 `external_command` 패턴, D5 augmented PATH)로 GET 요청을 보내고 JSON을
/// 파싱한다. 연결 실패·비-JSON 응답은 모두 `None`으로 수렴시켜 호출부가 "실패 시 빈 값"
/// 규칙을 균일하게 적용할 수 있게 한다.
async fn curl_get_json(url: &str) -> Option<serde_json::Value> {
    let mut cmd = external_command("curl").ok()?;
    let output = cmd.args(["-s", "-m", "3", url]).output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

async fn curl_post_json(url: &str, body: &serde_json::Value) -> Option<serde_json::Value> {
    let mut cmd = external_command("curl").ok()?;
    let body_str = body.to_string();
    let output = cmd
        .args([
            "-s",
            "-m",
            "10",
            "-X",
            "POST",
            url,
            "-H",
            "Content-Type: application/json",
            "-d",
            &body_str,
        ])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// `kubectl get deploy prefect -o json`의 `status.availableReplicas`로 준비 여부를
/// 판정한다(colima.rs `get_cluster_status`의 deploy JSON 패턴과 동일). `Ok(false)` only when
/// the server answered; a probe that observed nothing is `Err` (D22).
async fn prefect_server_ready(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    namespace: &str,
) -> Result<bool, String> {
    let args = [
        "--context",
        context,
        "get",
        "deploy",
        "prefect",
        "-n",
        namespace,
        "-o",
        "json",
    ];
    let output = kubectl.run(args, None, limit).await.map_err(|e| {
        run_error(
            e,
            "kubectl get deploy failed",
            Op::Read,
            &format!("{context}/{namespace}"),
            &check_command(&[
                "--context",
                context,
                "get",
                "deploy",
                "prefect",
                "-n",
                namespace,
            ]),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("Error from server (NotFound)") {
            return Ok(false);
        }
        return Err(format!(
            "kubectl get deploy failed: {}",
            shown_error(&stderr)
        ));
    }
    let json = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .map_err(|e| format!("kubectl get deploy returned unreadable JSON: {e}"))?;
    Ok(json["status"]["availableReplicas"].as_u64().unwrap_or(0) > 0)
}

/// `(server_ready, server_probe_error)`. The app's own VM that is stopped or not yet created
/// has no server: that is known, not a failed read, so it is not ready and there is no error.
async fn prefect_state(
    kubectl: &Kubectl,
    colima: Result<tokio::process::Command, String>,
    limit: Duration,
    context: &str,
    namespace: &str,
) -> (bool, Option<String>) {
    match prefect_server_ready(kubectl, limit, context, namespace).await {
        Ok(ready) => (ready, None),
        Err(_)
            if context == colima_context()
                && app_vm_down(kubectl, colima, context, limit).await =>
        {
            (false, None)
        }
        Err(e) => (false, Some(e)),
    }
}

async fn check_prefect_server() -> (bool, Option<String>) {
    let (context, namespace) = crate::services::deploy_target::active_context();
    match Kubectl::find() {
        Ok(kubectl) => {
            let colima = colima_command();
            prefect_state(&kubectl, colima, READ_LIMIT, &context, &namespace).await
        }
        Err(e) => (false, Some(e)),
    }
}

/// A cold import of a large package (lm-eval pulls in torch) after a restart takes a while.
const IMPORT_LIMIT: Duration = Duration::from_secs(60);

/// Whether `python` can import `module`. `None` when that was not learned.
async fn import_check(python: &std::path::Path, module: &str, limit: Duration) -> Option<bool> {
    if !python.is_file() {
        return Some(false);
    }
    let mut command = external_command_at(python, None);
    command.args(["-c", &format!("import {module}")]);
    let output = run(command, None, limit).await;
    output.ok().map(|out| out.status.success())
}

async fn check_env(module: &str) -> Option<bool> {
    let Ok(venv_py) = venv_python() else {
        return Some(false);
    };
    import_check(&venv_py, module, IMPORT_LIMIT).await
}

/// `POST /flow_runs/filter`(실기기 실측, 2026-07-23 prefect 3.7.8)로 최근 실행 5건을
/// 최신순으로 조회한다. 포워딩 미활성 등 어떤 이유로든 실패하면 빈 배열을 반환한다.
async fn fetch_recent_flow_runs(reading: &Reading) -> Result<Vec<FlowRunInfo>, String> {
    let prefect = reading.endpoint("prefect")?;
    let body = serde_json::json!({ "limit": 5, "sort": "START_TIME_DESC" });
    let url = format!("{}/api/flow_runs/filter", prefect.url);
    let Some(value) = curl_post_json(&url, &body).await else {
        return Ok(Vec::new());
    };
    let Some(arr) = value.as_array() else {
        return Ok(Vec::new());
    };
    let runs = arr
        .iter()
        .filter_map(|r| {
            Some(FlowRunInfo {
                id: r.get("id")?.as_str()?.to_string(),
                name: r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                state_type: r
                    .get("state_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("UNKNOWN")
                    .to_string(),
                state_name: r
                    .get("state_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .collect();
    Ok(runs)
}

#[tauri::command]
pub async fn get_prefect_status(
    app: tauri::AppHandle,
    state: State<'_, PrefectState>,
) -> Result<PrefectStatus, String> {
    let ((server_ready, server_probe_error), env_installed, eval_env_installed) = tokio::join!(
        check_prefect_server(),
        check_env("prefect"),
        // lm-eval-harness, the evaluation stack (D20).
        check_env("lm_eval")
    );

    let runner_pid = *state.runner_pid.lock().map_err(|e| e.to_string())?;
    // Another cluster's runs are not listed as the saved target's (D70).
    let runs = match server_ready {
        true => match Reading::take(&app).await {
            Ok(reading) => fetch_recent_flow_runs(&reading).await,
            Err(e) => Err(e),
        },
        false => Ok(Vec::new()),
    };
    let (recent_runs, recent_runs_refusal) = match runs {
        Ok(runs) => (runs, None),
        Err(e) => (Vec::new(), Some(e)),
    };

    Ok(PrefectStatus {
        server_ready,
        server_probe_error,
        env_installed,
        eval_env_installed,
        runner_running: runner_pid.is_some(),
        runner_pid,
        recent_runs,
        recent_runs_refusal,
    })
}

async fn run_prefect_env_setup_inner() -> Result<(), String> {
    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found. Run setup_mlx_env in MLX Studio first.".into());
    }

    let pip = venv_pip()?;
    let out = tokio::process::Command::new(&pip)
        .args(["install", "-U", "prefect"])
        .env("PATH", augmented_path())
        .output()
        .await
        .map_err(|e| format!("Failed to run pip install: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "prefect installation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

async fn run_prefect_env_setup(app: tauri::AppHandle) {
    let result = run_prefect_env_setup_inner().await;
    let state = app.state::<PrefectState>();
    let mut guard = match state.env_setup.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    match result {
        Ok(()) => {
            guard.state = "done".into();
            guard.error = None;
        }
        Err(e) => {
            guard.state = "error".into();
            guard.error = Some(e);
        }
    }
}

#[tauri::command]
pub async fn setup_prefect_env(
    app: tauri::AppHandle,
    state: State<'_, PrefectState>,
) -> Result<String, String> {
    // D60: the venv is being swapped out — do not install into or run from it.
    crate::commands::mlx::refuse_during_env_rebuild(&app, "install Prefect")?;
    {
        let mut guard = state.env_setup.lock().map_err(|e| e.to_string())?;
        if guard.state == "installing" {
            return Err("Prefect installation is already in progress.".into());
        }
        guard.state = "installing".into();
        guard.error = None;
    }

    tokio::spawn(run_prefect_env_setup(app));
    Ok("Started Prefect installation.".into())
}

/// `lm-eval[api]`를 설치한다(`api` extra는 `local-completions` 모델 타입에 필요한
/// `tenacity`/`tiktoken`을 포함 — 실기기 실측 2026-07-23: extra 없이 설치하면
/// `ModuleNotFoundError: tenacity`로 즉시 실패). `run_prefect_env_setup_inner`와 동일
/// 패턴, venv 부재 시 즉시 Err.
async fn run_eval_env_setup_inner() -> Result<(), String> {
    let venv_py = venv_python()?;
    if !venv_py.is_file() {
        return Err("MLX venv not found. Run setup_mlx_env in MLX Studio first.".into());
    }

    let pip = venv_pip()?;
    let out = tokio::process::Command::new(&pip)
        .args(["install", "-U", "lm-eval[api]"])
        .env("PATH", augmented_path())
        .output()
        .await
        .map_err(|e| format!("Failed to run pip install: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "lm-eval installation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

async fn run_eval_env_setup(app: tauri::AppHandle) {
    let result = run_eval_env_setup_inner().await;
    let state = app.state::<PrefectState>();
    let mut guard = match state.eval_env_setup.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    match result {
        Ok(()) => {
            guard.state = "done".into();
            guard.error = None;
        }
        Err(e) => {
            guard.state = "error".into();
            guard.error = Some(e);
        }
    }
}

#[tauri::command]
pub async fn setup_eval_env(
    app: tauri::AppHandle,
    state: State<'_, PrefectState>,
) -> Result<String, String> {
    // D60: the venv is being swapped out — do not install into or run from it.
    crate::commands::mlx::refuse_during_env_rebuild(&app, "install the eval packages")?;
    {
        let mut guard = state.eval_env_setup.lock().map_err(|e| e.to_string())?;
        if guard.state == "installing" {
            return Err("Eval environment installation is already in progress.".into());
        }
        guard.state = "installing".into();
        guard.error = None;
    }

    tokio::spawn(run_eval_env_setup(app));
    Ok("Started eval environment (lm-eval) installation.".into())
}

async fn collect_stderr(stderr: tokio::process::ChildStderr) -> String {
    let mut lines = BufReader::new(stderr).lines();
    let mut buf = String::new();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if buf.len() < 4000 {
                    buf.push_str(&line);
                    buf.push('\n');
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    buf
}

/// 러너 Child의 종료를 백그라운드에서 대기한다. `mlx.rs::run_serving_reader`와 동일한
/// "still_current" 판별 패턴 — `stop_prefect_runner`가 의도적으로 정지시킨 경우
/// (state.runner_pid를 먼저 비움)에는 조용히 반환하고, 아무도 멈추라 하지 않았는데
/// 죽었으면 `last_runner_error`에 원인을 남긴다.
async fn run_runner_reader(app: tauri::AppHandle, mut child: tokio::process::Child, pid: u32) {
    let stderr = child.stderr.take();
    let stderr_task = stderr.map(|err| tokio::spawn(collect_stderr(err)));

    let exit = child.wait().await;
    let stderr_text = if let Some(t) = stderr_task {
        t.await.unwrap_or_default()
    } else {
        String::new()
    };

    let state = app.state::<PrefectState>();
    let still_current = {
        let guard = match state.runner_pid.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        *guard == Some(pid)
    };
    if !still_current {
        return;
    }
    if let Ok(mut guard) = state.runner_pid.lock() {
        *guard = None;
    }

    let mut err_guard = match state.last_runner_error.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    match exit {
        Ok(status) if status.success() => {
            *err_guard = None;
        }
        Ok(status) => {
            *err_guard = Some(if stderr_text.trim().is_empty() {
                format!("Prefect runner exited unexpectedly ({status})")
            } else {
                format!(
                    "Prefect runner exited unexpectedly ({status}): {}",
                    stderr_text.trim()
                )
            });
        }
        Err(e) => {
            *err_guard = Some(format!("Failed to wait for runner process: {e}"));
        }
    }
}

#[tauri::command]
pub async fn start_prefect_runner(
    app: tauri::AppHandle,
    state: State<'_, PrefectState>,
) -> Result<String, String> {
    // D60: the venv is being swapped out — do not install into or run from it.
    crate::commands::mlx::refuse_during_env_rebuild(&app, "start the Prefect runner")?;
    // D70: the runner polls one cluster and records into its MLflow.
    let target = RunnerTarget::of(&Reading::take(&app).await?)?;
    // "이미 실행 중" 체크와 상태 세팅을 같은 락 스코프 안에서 원자적으로 수행해 TOCTOU를
    // 없앤다(mlx.rs::run_mlx_finetune과 동일 패턴) — 체크 이후 스폰 이전에 락을 놓아버리면
    // 동시에 들어온 두 번째 호출이 같은 체크를 통과해 러너를 중복 기동할 수 있다. sentinel
    // `Some(0)`을 먼저 심어 그 창을 없애고, 스폰 실패 시 이전 값(`prev_runner_pid`)으로
    // 롤백한다.
    let prev_runner_pid = {
        let mut guard = state.runner_pid.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("Prefect runner is already running.".into());
        }
        let prev = *guard;
        *guard = Some(0);
        prev
    };

    let spawn_result = (|| -> Result<(u32, tokio::process::Child), String> {
        let venv_py = venv_python()?;
        if !venv_py.is_file() {
            return Err("MLX venv not found. Run setup_mlx_env first.".into());
        }

        let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
        let runner_script =
            resolve_bundled_resource(&resource_dir, "scripts/prefect/host_runner.py");
        if !runner_script.is_file() {
            return Err(format!(
                "Prefect runner script not found: {}",
                runner_script.display()
            ));
        }

        // lm_eval/ingest 서브프로세스를 띄우는 러너이므로
        // D17과 동일하게 새 프로세스 그룹의 리더로 기동해, 정지 시 그룹 전체(-pid)로
        // 시그널을 보내면 트리 전체가 함께 종료되도록 한다.
        let child = tokio::process::Command::new(&venv_py)
            .arg(&runner_script)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("PATH", augmented_path())
            .env("PREFECT_API_URL", target.prefect_api())
            // 평가 결과 기록 대상도 같은 이유로 주입한다 — host_runner.py의 폴백은
            // 5001 고정이라 대체 포트가 선택되면 기록이 사라진다(D1 개정).
            .env("MLFLOW_TRACKING_URI", &target.mlflow.url)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("Failed to start Prefect runner: {e}"))?;

        let pid = child.id().ok_or_else(|| "Failed to get PID.".to_string())?;

        Ok((pid, child))
    })();

    match spawn_result {
        Ok((pid, child)) => {
            *state.runner_target.lock().map_err(|e| e.to_string())? = Some(target);
            {
                let mut guard = state.runner_pid.lock().map_err(|e| e.to_string())?;
                *guard = Some(pid);
            }
            {
                let mut err_guard = state.last_runner_error.lock().map_err(|e| e.to_string())?;
                *err_guard = None;
            }

            tokio::spawn(run_runner_reader(app, child, pid));

            Ok(format!("Started Prefect runner (PID {pid})."))
        }
        Err(e) => {
            if let Ok(mut guard) = state.runner_pid.lock() {
                *guard = prev_runner_pid;
            }
            Err(e)
        }
    }
}

fn terminate_process_group(pid: u32) {
    let target = -(pid as i32);
    unsafe {
        libc::kill(target, libc::SIGTERM);
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    let alive = unsafe { libc::kill(pid as i32, 0) == 0 };
    if alive {
        unsafe {
            libc::kill(target, libc::SIGKILL);
        }
    }
}

#[tauri::command]
pub async fn stop_prefect_runner(state: State<'_, PrefectState>) -> Result<String, String> {
    let pid = {
        let guard = state.runner_pid.lock().map_err(|e| e.to_string())?;
        match *guard {
            Some(p) => p,
            None => return Err("No Prefect runner is running.".into()),
        }
    };

    tokio::task::spawn_blocking(move || terminate_process_group(pid))
        .await
        .map_err(|e| format!("Failed to wait for process termination: {e}"))?;

    {
        let mut guard = state.runner_pid.lock().map_err(|e| e.to_string())?;
        if *guard == Some(pid) {
            *guard = None;
        }
    }

    Ok("Stopped Prefect runner.".into())
}

/// The evaluate deployment this app triggers. Mirrors `host_runner.py`; renamed for D66 so a
/// runner started by an older build never gets the run and the lookup can say to restart it.
const EVALUATE_DEPLOYMENT: &str = "served-model";

/// D66: what to evaluate comes from the app's own serving state, never from the frontend or
/// the server's model list. Returns the flow run parameters or why nothing can be evaluated.
fn evaluation_parameters(
    serving: Option<ServingStatus>,
    serving_port: u16,
    tasks: &str,
    limit: u32,
) -> Result<serde_json::Value, String> {
    let Some(serving) = serving else {
        return Err(
            "No model is being served by the app. Start serving in MLX Studio first; a server \
             started outside the app cannot be evaluated."
                .into(),
        );
    };
    if serving.pid == 0 {
        return Err("Model serving is still starting. Try again when it is running.".into());
    }
    if serving.port != serving_port {
        return Err(format!(
            "The app is serving on port {}, not {serving_port}. Only the served model can be \
             evaluated.",
            serving.port
        ));
    }
    if serving.runtime == MlxRuntime::MlxVlm {
        return Err(
            "Evaluation needs /v1/completions, which the mlx-vlm server does not provide.".into(),
        );
    }
    Ok(serde_json::json!({
        "serving_url": format!("http://127.0.0.1:{serving_port}/v1"),
        "model": serving.model_path,
        "adapter_path": serving.adapter_path,
        "serving_pid": serving.pid,
        "tasks": tasks,
        "limit": limit,
    }))
}

/// `GET /deployments/name/evaluate/{EVALUATE_DEPLOYMENT}`로 evaluate
/// deployment id를 조회해 `POST /deployments/{id}/create_flow_run`으로 flow run을 생성한다. `serving_port`로 `host_runner.py::evaluate_flow`의 `serving_url` 파라미터
/// (`http://127.0.0.1:{port}/v1`)를 구성 — mlx_lm.server는 IPv4(127.0.0.1)에만 bind하므로
/// `localhost`를 쓰지 않는다(mistakes-log.md 2026-07-21 macOS 항목).
#[tauri::command]
pub async fn trigger_evaluate_flow(
    app: tauri::AppHandle,
    state: State<'_, PrefectState>,
    mlx_state: State<'_, MlxState>,
    tasks: String,
    limit: u32,
    serving_port: u16,
) -> Result<String, String> {
    if tasks.trim().is_empty() {
        return Err("tasks must not be empty.".into());
    }
    if limit == 0 {
        return Err("limit must be at least 1.".into());
    }

    // Cloned so the lock is released before the first await.
    let serving = mlx_state.serving.lock().map_err(|e| e.to_string())?.clone();
    let parameters = evaluation_parameters(serving, serving_port, &tasks, limit)?;

    // A runner started outside this app has no record; its deployment is used as before.
    let running = state
        .runner_pid
        .lock()
        .map_err(|e| e.to_string())?
        .is_some();
    let runner = state
        .runner_target
        .lock()
        .map_err(|e| e.to_string())?
        .clone();
    let reading = Reading::take(&app).await?;
    create_flow_run(&reading, runner.filter(|_| running).as_ref(), parameters).await
}

/// D70: both the flow run and the metrics it records go to the saved target, or nothing is
/// created.
async fn create_flow_run(
    reading: &Reading,
    runner: Option<&RunnerTarget>,
    parameters: serde_json::Value,
) -> Result<String, String> {
    let target = RunnerTarget::of(reading)?;
    if runner.is_some_and(|started| *started != target) {
        return Err(reading.refusal("runner_stale", "prefect").into());
    }
    let api = target.prefect_api();

    let deployment = curl_get_json(&format!(
        "{api}/deployments/name/evaluate/{EVALUATE_DEPLOYMENT}"
    ))
    .await
    .ok_or_else(|| {
        "Cannot connect to Prefect server — check that port-forwarding (4200) is active."
            .to_string()
    })?;
    let deployment_id = deployment
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            "evaluate deployment not found. Stop and start the Prefect runner, then try again \
             (a runner started before an app upgrade cannot evaluate the served model)."
                .to_string()
        })?;

    let body = serde_json::json!({ "parameters": parameters });

    let run = curl_post_json(
        &format!("{api}/deployments/{deployment_id}/create_flow_run"),
        &body,
    )
    .await
    .ok_or_else(|| "flow run creation request failed.".to_string())?;

    run.get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Failed to read id from flow run response.".to_string())
}

/// MLflow experiment "kubemetal-eval"의 최근 run들을 조회해 평탄화한다
/// (`host_runner.py::evaluate_flow`의 `_flatten_metrics`가 남기는 `"task/metric/filter"`
/// 메트릭 키 형식 실측 2026-07-23 기준 — 첫 `/`를 기준으로 task/metric을 분리). experiment가
/// 아직 없거나(평가를 한 번도 실행하지 않음) MLflow에 연결할 수 없으면 빈 배열을 반환한다
/// (다른 조회 커맨드들과 동일한 "실패 시 빈 값" 규칙).
#[tauri::command]
pub async fn get_eval_results(app: tauri::AppHandle) -> Result<Vec<EvalMetric>, String> {
    eval_results_at(&Reading::take(&app).await?).await
}

/// Refused unless MLflow is the saved target's (D70): an empty list would read as "none".
async fn eval_results_at(reading: &Reading) -> Result<Vec<EvalMetric>, String> {
    let mlflow = reading.endpoint("mlflow")?;
    let Some(exp) = curl_get_json(&format!(
        "{}/api/2.0/mlflow/experiments/get-by-name?experiment_name=kubemetal-eval",
        mlflow.url
    ))
    .await
    else {
        return Ok(Vec::new());
    };
    let Some(experiment_id) = exp
        .get("experiment")
        .and_then(|e| e.get("experiment_id"))
        .and_then(|v| v.as_str())
    else {
        return Ok(Vec::new());
    };

    let body = serde_json::json!({
        "experiment_ids": [experiment_id],
        "max_results": 10,
        "order_by": ["attribute.start_time DESC"],
    });
    let Some(search) =
        curl_post_json(&format!("{}/api/2.0/mlflow/runs/search", mlflow.url), &body).await
    else {
        return Ok(Vec::new());
    };
    let Some(runs) = search.get("runs").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for run in runs {
        let Some(run_id) = run
            .get("info")
            .and_then(|i| i.get("run_id"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let Some(metrics) = run
            .get("data")
            .and_then(|d| d.get("metrics"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for m in metrics {
            let (Some(key), Some(value)) = (
                m.get("key").and_then(|v| v.as_str()),
                m.get("value").and_then(|v| v.as_f64()),
            ) else {
                continue;
            };
            let timestamp_ms = m.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
            let (task, metric) = match key.split_once('/') {
                Some((t, rest)) => (t.to_string(), rest.to_string()),
                None => (String::new(), key.to_string()),
            };
            out.push(EvalMetric {
                run_id: run_id.to_string(),
                task,
                metric,
                value,
                timestamp_ms,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn serving() -> ServingStatus {
        ServingStatus {
            pid: 4242,
            port: 8080,
            model_path: "/m/My Models/a".into(),
            adapter_path: None,
            runtime: MlxRuntime::MlxLm,
        }
    }

    fn refusal(serving: Option<ServingStatus>, port: u16) -> String {
        evaluation_parameters(serving, port, "gsm8k", 1).unwrap_err()
    }

    #[test]
    fn refuses_when_the_app_serves_nothing() {
        assert!(refusal(None, 8080).contains("No model is being served"));
    }

    #[test]
    fn refuses_while_serving_is_starting() {
        let starting = ServingStatus {
            pid: 0,
            ..serving()
        };
        assert!(refusal(Some(starting), 8080).contains("still starting"));
    }

    #[test]
    fn refuses_a_port_other_than_the_served_one() {
        assert!(refusal(Some(serving()), 8081).contains("serving on port 8080, not 8081"));
    }

    #[test]
    fn refuses_mlx_vlm() {
        let vlm = ServingStatus {
            runtime: MlxRuntime::MlxVlm,
            ..serving()
        };
        assert!(refusal(Some(vlm), 8080).contains("mlx-vlm"));
    }

    #[test]
    fn sends_the_served_identity() {
        let parameters = evaluation_parameters(Some(serving()), 8080, "gsm8k", 8).unwrap();
        assert_eq!(
            parameters,
            serde_json::json!({
                "serving_url": "http://127.0.0.1:8080/v1",
                "model": "/m/My Models/a",
                "adapter_path": null,
                "serving_pid": 4242,
                "tasks": "gsm8k",
                "limit": 8,
            })
        );
        let adapted = ServingStatus {
            adapter_path: Some("/a/mine".into()),
            ..serving()
        };
        let parameters = evaluation_parameters(Some(adapted), 8080, "gsm8k", 8).unwrap();
        assert_eq!(parameters["adapter_path"], "/a/mine");
    }

    #[test]
    fn host_runner_registers_the_deployment_this_app_triggers() {
        let runner = include_str!("../../../scripts/prefect/host_runner.py");
        assert!(runner.contains(&format!("to_deployment(name=\"{EVALUATE_DEPLOYMENT}\")")));
    }
}

#[cfg(test)]
mod target_tests;

#[cfg(test)]
mod bounded_tests {
    use super::*;
    use crate::services::bounded::tests::{cut_body, StandIn, HANG};
    use crate::test_wait::HANG_LIMIT;

    async fn ready(script: &str) -> Result<bool, String> {
        let stand = StandIn::new(script);
        prefect_server_ready(&stand.kubectl(), HANG_LIMIT, "c", "ns").await
    }

    #[tokio::test]
    async fn only_an_answer_says_the_server_is_not_ready() {
        let stand = StandIn::new(HANG);
        let probed = stand
            .cut(|limit| {
                let kubectl = stand.kubectl();
                async move { prefect_server_ready(&kubectl, limit, "c", "ns").await }
            })
            .await;
        assert_eq!(cut_body(&probed.unwrap_err())["target"], "c/ns");
        let up = "sleep 0.3\necho '{\"status\":{\"availableReplicas\":1}}'";
        assert_eq!(ready(up).await, Ok(true));
        assert_eq!(ready("echo '{\"status\":{}}'").await, Ok(false));
        let absent = "echo 'Error from server (NotFound): deployments.apps \"prefect\" not found' >&2\nexit 1";
        assert_eq!(ready(absent).await, Ok(false));
        let refused = "echo 'The connection to the server h was refused token=Zq1' >&2\nexit 1";
        let why = ready(refused).await.unwrap_err();
        assert!(why.contains("was refused") && !why.contains("Zq1"), "{why}");
        assert!(ready("echo garbage").await.is_err());
    }

    /// What kubectl 1.38 prints when nothing listens: retries, then the line that says it.
    #[tokio::test]
    async fn an_error_is_the_line_that_states_it() {
        let retry = "E1228 1 memcache.go:381] \"Unhandled Error\" err=\"refused\"";
        let said = "The connection to the server 127.0.0.1:36443 was refused - did you specify the right host or port?";
        let why = ready(&format!(
            "cat >&2 <<'END'\n{retry}\n{retry}\n{said}\nEND\nexit 1"
        ))
        .await
        .unwrap_err();
        assert_eq!(why, format!("kubectl get deploy failed: {said}"));
    }

    /// A probe that fails against the app's own VM: with no context yet, or Colima stopped,
    /// there is no server to be unsure about. Running, starting or another cluster: the error.
    #[tokio::test]
    async fn a_stopped_or_missing_own_vm_is_not_an_unknown_server() {
        let own = colima_context();
        let kubectl = |contexts: &str| {
            StandIn::new(&format!(
                "case \"$*\" in *get-contexts*) {contexts};; *) echo 'error: refused' >&2; exit 1;; esac"
            ))
        };
        let colima = |said: &str| StandIn::new(said);
        let known = format!("echo {own}");
        let stopped =
            "echo 'level=fatal msg=\"colima [profile=kubemetal] is not running\"' >&2; exit 1";
        let running = "echo '{\"kubernetes\":true}'";
        let unsure = "echo 'level=fatal msg=\"cannot read status\"' >&2; exit 1";
        let failed = (
            false,
            Some("kubectl get deploy failed: error: refused".to_string()),
        );
        for (contexts, status, context, expected) in [
            // No context, but the VM is observed running: something else is wrong.
            ("echo other", running, own, failed.clone()),
            ("echo other", stopped, own, (false, None)),
            ("echo other", unsure, own, (false, None)),
            (&known, stopped, own, (false, None)),
            (&known, running, own, failed.clone()),
            (&known, unsure, own, failed.clone()),
            (&known, "echo garbage", own, failed.clone()),
            ("exit 1", stopped, own, (false, None)),
            ("echo other", stopped, "external", failed.clone()),
        ] {
            let kubectl = kubectl(contexts);
            let colima = colima(status);
            let command =
                crate::services::process::external_command_at(&colima.0.join("kubectl"), None);
            let program = kubectl.kubectl();
            let state = prefect_state(&program, Ok(command), HANG_LIMIT, context, "ns");
            assert_eq!(state.await, expected, "{contexts} {status} {context}");
        }
        // No colima to ask: nothing is known to be stopped.
        let kubectl = kubectl(&known);
        let program = kubectl.kubectl();
        let state = prefect_state(&program, Err("no".into()), HANG_LIMIT, own, "ns");
        assert_eq!(state.await, failed);
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use crate::services::bounded::tests::StandIn;
    use crate::test_wait::HANG_LIMIT;

    /// #412: the screens share one read, so an import that never ends froze them; a cut one
    /// is unknown, never "not installed".
    #[tokio::test]
    async fn an_import_that_does_not_answer_is_unknown() {
        for (script, expected) in [
            ("exec sleep 300", None),
            ("exit 0", Some(true)),
            ("exit 1", Some(false)),
        ] {
            let stand = StandIn::new(script);
            let python = stand.0.join("kubectl");
            // Long enough for a busy host to start the ones that answer.
            let limit = match expected {
                None => Duration::from_millis(200),
                Some(_) => HANG_LIMIT,
            };
            let check = import_check(&python, "prefect", limit);
            let got = tokio::time::timeout(HANG_LIMIT, check).await;
            assert_eq!(got.expect("never returned"), expected, "{script}");
        }
        let missing = import_check(std::path::Path::new("/no/python"), "prefect", HANG_LIMIT);
        assert_eq!(missing.await, Some(false));
    }
}
