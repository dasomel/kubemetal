use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::Manager;

use crate::commands::local_inference_ops::{
    preflight_local_inference_model_load, AdmissionDecision, ModelLoadPreflightRequest,
};
use crate::services::local_inference::{
    build_omlx_command, endpoint_for, loopback_http_request, omlx_model_action, pid_is_running,
    probe_all_runtimes, probe_live_runtime, probe_runtime, terminate_pid,
    LocalInferenceRuntimeKind, RuntimeLaunchConfig, RuntimeLiveStatus, RuntimeProbe,
};
use crate::services::mlx_serving_recovery::{
    compute_omlx_fingerprint, mark_serving_history_verified, record_omlx_serving_start,
    replace_running_config, serving_history_path, settle_after_start,
};
use crate::services::ports::is_port_free;

#[derive(Debug, Serialize)]
pub struct LocalInferenceStatus {
    pub preferred_runtime: Option<LocalInferenceRuntimeKind>,
    pub runtimes: Vec<RuntimeProbe>,
    pub managed_process: Option<ManagedRuntimeProcess>,
    pub last_exit: Option<RuntimeExitEvidence>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedRuntimeProcess {
    pub runtime: LocalInferenceRuntimeKind,
    pub pid: u32,
    pub endpoint: String,
    pub running: bool,
    pub started_at_epoch_ms: u128,
    /// What this process was started with, so the UI never has to infer it from its form.
    pub config: RuntimeLaunchConfig,
    pub config_fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeExitEvidence {
    pub runtime: LocalInferenceRuntimeKind,
    pub pid: u32,
    pub endpoint: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub expected_stop: bool,
    pub observed_at_epoch_ms: u128,
    pub detail: Option<String>,
}

#[derive(Default)]
pub struct LocalInferenceState {
    managed: Mutex<Option<ManagedRuntimeProcess>>,
    last_exit: Mutex<Option<RuntimeExitEvidence>>,
    stopping_pid: Mutex<Option<u32>>,
    /// Held for the whole of an oMLX start, stop or revert.
    lifecycle_busy: AtomicBool,
}

#[derive(Debug)]
pub struct OmlxLifecycleGuard<'a> {
    reserved: &'a AtomicBool,
}

impl Drop for OmlxLifecycleGuard<'_> {
    fn drop(&mut self) {
        self.reserved.store(false, Ordering::SeqCst);
    }
}

impl LocalInferenceState {
    fn claim_lifecycle(&self) -> Result<OmlxLifecycleGuard<'_>, String> {
        self.lifecycle_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "An oMLX start, stop or revert is already in progress.".to_string())?;
        Ok(OmlxLifecycleGuard {
            reserved: &self.lifecycle_busy,
        })
    }
}

/// oMLX 0.8.7 drains requests for 5 s, unloads every engine, then waits up to 60 s for its MLX
/// worker before it exits by itself.
const OMLX_STOP_WINDOW: Duration = Duration::from_secs(90);
const OMLX_SETTLE_WINDOW: Duration = Duration::from_secs(15);
const OMLX_HEALTHCHECK_INTERVAL: Duration = Duration::from_secs(2);
const OMLX_HEALTHCHECK_MAX_ATTEMPTS: u32 = 30;

pub(crate) fn should_mark_omlx_verified(
    current_pid: Option<u32>,
    started_pid: u32,
    health_status: Option<u16>,
) -> bool {
    current_pid == Some(started_pid) && health_status == Some(200)
}

#[derive(Debug, Deserialize)]
pub struct RuntimeLiveProbeRequest {
    pub runtime: LocalInferenceRuntimeKind,
    pub endpoint: String,
    pub api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OmlxModelActionRequest {
    pub endpoint: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub estimated_memory_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct RuntimeActionResult {
    pub ok: bool,
    pub status_code: Option<u16>,
    pub detail: Option<String>,
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn managed_process(state: &LocalInferenceState) -> Result<Option<ManagedRuntimeProcess>, String> {
    let mut guard = state
        .managed
        .lock()
        .map_err(|_| "Local inference state lock poisoned".to_string())?;
    if let Some(process) = guard.as_mut() {
        process.running = pid_is_running(process.pid);
        if !process.running {
            *guard = None;
        }
    }
    Ok(guard.clone())
}

fn last_exit(state: &LocalInferenceState) -> Result<Option<RuntimeExitEvidence>, String> {
    state
        .last_exit
        .lock()
        .map(|guard| guard.clone())
        .map_err(|_| "Local inference exit-evidence lock poisoned".to_string())
}

#[tauri::command]
pub async fn get_local_inference_status(
    state: tauri::State<'_, LocalInferenceState>,
) -> Result<LocalInferenceStatus, String> {
    let runtimes = probe_all_runtimes().await;
    let preferred_runtime = runtimes
        .iter()
        .find(|r| r.runtime == LocalInferenceRuntimeKind::Omlx && r.installed)
        .or_else(|| {
            runtimes
                .iter()
                .find(|r| r.runtime == LocalInferenceRuntimeKind::MlxLm && r.installed)
        })
        .map(|r| r.runtime);

    Ok(LocalInferenceStatus {
        preferred_runtime,
        runtimes,
        managed_process: managed_process(&state)?,
        last_exit: last_exit(&state)?,
    })
}

#[tauri::command]
pub async fn probe_local_inference_runtime(
    runtime: LocalInferenceRuntimeKind,
) -> Result<RuntimeProbe, String> {
    Ok(probe_runtime(runtime).await)
}

#[tauri::command]
pub async fn probe_local_inference_live(
    request: RuntimeLiveProbeRequest,
) -> Result<RuntimeLiveStatus, String> {
    Ok(probe_live_runtime(
        request.runtime,
        &request.endpoint,
        request.api_key.as_deref(),
    )
    .await)
}

#[tauri::command]
pub async fn start_local_inference_runtime(
    app: tauri::AppHandle,
    config: RuntimeLaunchConfig,
    state: tauri::State<'_, LocalInferenceState>,
) -> Result<ManagedRuntimeProcess, String> {
    let _lifecycle = state.claim_lifecycle()?;
    start_runtime(app, config, &state).await
}

/// The caller holds the lifecycle reservation.
async fn start_runtime(
    app: tauri::AppHandle,
    config: RuntimeLaunchConfig,
    state: &LocalInferenceState,
) -> Result<ManagedRuntimeProcess, String> {
    if let Some(existing) = managed_process(state)? {
        return Err(format!(
            "A KubeMetal-managed local inference runtime is already running (pid {}, {:?})",
            existing.pid, existing.runtime
        ));
    }

    let endpoint = endpoint_for(config.port);
    let live = probe_live_runtime(config.runtime, &endpoint, None).await;
    if live.reachable {
        return Err(format!(
            "Port {} already exposes a local inference server. KubeMetal will not take ownership of an existing process.",
            config.port
        ));
    }

    let mut command = build_omlx_command(&config).await?;
    let home_path = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "HOME is unavailable".to_string())?;
    let log_dir = home_path.join(".kubemetal").join("logs");
    let log_path = log_dir.join("omlx.log");
    // 로그 디렉터리 생성·파일 열기는 블로킹 FS 호출이라 async 커맨드 본문에서 직접 부르지 않는다.
    let (stdout, stderr) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        std::fs::create_dir_all(&log_dir)
            .map_err(|e| format!("Failed to create local inference log directory: {e}"))?;
        let stdout = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("Failed to open {}: {e}", log_path.display()))?;
        let stderr = stdout
            .try_clone()
            .map_err(|e| format!("Failed to clone oMLX log handle: {e}"))?;
        Ok((stdout, stderr))
    })
    .await
    .map_err(|e| format!("Log file task failed: {e}"))??;
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(false);

    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to start oMLX: {e}"))?;
    let pid = child
        .id()
        .ok_or_else(|| "oMLX started without a process id".to_string())?;
    let process = ManagedRuntimeProcess {
        runtime: config.runtime,
        pid,
        endpoint: endpoint.clone(),
        running: true,
        started_at_epoch_ms: epoch_ms(),
        config_fingerprint: compute_omlx_fingerprint(&config),
        config: config.clone(),
    };
    {
        let mut guard = state
            .managed
            .lock()
            .map_err(|_| "Local inference state lock poisoned".to_string())?;
        *guard = Some(process.clone());
    }
    {
        let mut guard = state
            .stopping_pid
            .lock()
            .map_err(|_| "Local inference stopping-state lock poisoned".to_string())?;
        *guard = None;
    }

    let history_path = serving_history_path(&home_path);
    let history_config = config.clone();
    let history_entry_id = match tokio::task::spawn_blocking(move || {
        record_omlx_serving_start(&history_path, history_config)
    })
    .await
    {
        Ok(Ok(entry)) => Some(entry.id),
        Ok(Err(e)) => {
            eprintln!("[omlx] Failed to record serving config history: {e}");
            None
        }
        Err(e) => {
            eprintln!("[omlx] Serving history task failed: {e}");
            None
        }
    };

    if let Some(entry_id) = history_entry_id {
        let verify_app = app.clone();
        let verify_endpoint = endpoint.clone();
        let verify_history_path = serving_history_path(&home_path);
        tokio::spawn(record_omlx_health_after_start(
            verify_app,
            pid,
            verify_endpoint,
            verify_history_path,
            entry_id,
        ));
    }

    let observed_process = process.clone();
    tokio::spawn(async move {
        let wait_result = child.wait().await;
        let state = app.state::<LocalInferenceState>();
        let expected_stop = {
            let mut stopping = match state.stopping_pid.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            if *stopping == Some(pid) {
                *stopping = None;
                true
            } else {
                false
            }
        };
        let (exit_code, success, detail) = match wait_result {
            Ok(status) => (status.code(), status.success(), None),
            Err(error) => (
                None,
                false,
                Some(format!("Failed to wait for process: {error}")),
            ),
        };
        let last_exit_lock = state.last_exit.lock();
        if let Ok(mut guard) = last_exit_lock {
            *guard = Some(RuntimeExitEvidence {
                runtime: observed_process.runtime,
                pid,
                endpoint: observed_process.endpoint.clone(),
                exit_code,
                success,
                expected_stop,
                observed_at_epoch_ms: epoch_ms(),
                detail,
            });
        }
        let managed_lock = state.managed.lock();
        if let Ok(mut guard) = managed_lock {
            if guard.as_ref().is_some_and(|managed| managed.pid == pid) {
                *guard = None;
            }
        }
    });

    Ok(process)
}

#[tauri::command]
pub async fn stop_local_inference_runtime(
    state: tauri::State<'_, LocalInferenceState>,
) -> Result<RuntimeActionResult, String> {
    let _lifecycle = state.claim_lifecycle()?;
    stop_runtime(&state, OMLX_STOP_WINDOW).await
}

/// The caller holds the lifecycle reservation.
async fn stop_runtime(
    state: &LocalInferenceState,
    window: Duration,
) -> Result<RuntimeActionResult, String> {
    let process = managed_process(state)?
        .ok_or_else(|| "No KubeMetal-managed local inference runtime is running".to_string())?;
    {
        let mut stopping = state
            .stopping_pid
            .lock()
            .map_err(|_| "Local inference stopping-state lock poisoned".to_string())?;
        *stopping = Some(process.pid);
    }
    if let Err(error) = terminate_pid(process.pid) {
        // A process that ended by itself is already stopped; the loop below reports it.
        if pid_is_running(process.pid) {
            if let Ok(mut stopping) = state.stopping_pid.lock() {
                *stopping = None;
            }
            return Err(error);
        }
    }

    let deadline = tokio::time::Instant::now() + window;
    loop {
        if !pid_is_running(process.pid) {
            return Ok(RuntimeActionResult {
                ok: true,
                status_code: None,
                detail: Some(format!("Process {} stopped after SIGTERM", process.pid)),
            });
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Err(format!(
        "oMLX (process {}) was told to stop and is still shutting down after {} seconds. Wait for it to exit before starting a configuration.",
        process.pid,
        window.as_secs()
    ))
}

#[tauri::command]
pub async fn load_omlx_model(
    app: tauri::AppHandle,
    request: OmlxModelActionRequest,
) -> Result<RuntimeActionResult, String> {
    let discovered_size = probe_live_runtime(
        LocalInferenceRuntimeKind::Omlx,
        &request.endpoint,
        request.api_key.as_deref(),
    )
    .await
    .models
    .into_iter()
    .find(|model| model.id == request.model_id)
    .and_then(|model| model.actual_size.or(model.estimated_size));
    let estimated_memory_bytes = discovered_size.or(request.estimated_memory_bytes);

    let preflight = preflight_local_inference_model_load(
        app,
        ModelLoadPreflightRequest {
            model_id: request.model_id.clone(),
            estimated_memory_bytes,
        },
    )
    .await?;
    if preflight.decision == AdmissionDecision::Deny {
        return Ok(RuntimeActionResult {
            ok: false,
            status_code: None,
            detail: Some(format!(
                "KubeMetal host guardrail denied model load: {}",
                preflight.reasons.join("; ")
            )),
        });
    }

    let response = omlx_model_action(
        &request.endpoint,
        &request.model_id,
        "load",
        request.api_key.as_deref(),
    )
    .await?;
    let mut detail = (!response.body.trim().is_empty()).then_some(response.body);
    if preflight.decision == AdmissionDecision::Warn {
        let warning = format!("Guardrail warning: {}", preflight.reasons.join("; "));
        detail = Some(match detail {
            Some(existing) => format!("{warning}\n{existing}"),
            None => warning,
        });
    }
    Ok(RuntimeActionResult {
        ok: (200..300).contains(&response.status),
        status_code: Some(response.status),
        detail,
    })
}

#[tauri::command]
pub async fn unload_omlx_model(
    request: OmlxModelActionRequest,
) -> Result<RuntimeActionResult, String> {
    let response = omlx_model_action(
        &request.endpoint,
        &request.model_id,
        "unload",
        request.api_key.as_deref(),
    )
    .await?;
    Ok(RuntimeActionResult {
        ok: (200..300).contains(&response.status),
        status_code: Some(response.status),
        detail: (!response.body.trim().is_empty()).then_some(response.body),
    })
}

async fn record_omlx_health_after_start(
    app: tauri::AppHandle,
    pid: u32,
    endpoint: String,
    history_path: std::path::PathBuf,
    entry_id: String,
) {
    for _ in 0..OMLX_HEALTHCHECK_MAX_ATTEMPTS {
        let still_current = {
            let state = app.state::<LocalInferenceState>();
            state
                .managed
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|m| m.pid))
                == Some(pid)
        };
        if !still_current {
            return;
        }
        let status = loopback_http_request(&endpoint, "GET", "/health", None, None)
            .await
            .ok()
            .map(|r| r.status);
        let current_pid = {
            let state = app.state::<LocalInferenceState>();
            state
                .managed
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|m| m.pid))
        };
        if should_mark_omlx_verified(current_pid, pid, status) {
            if let Err(e) = tokio::task::spawn_blocking(move || {
                mark_serving_history_verified(&history_path, &entry_id)
            })
            .await
            .map_err(|e| format!("oMLX history verification task failed: {e}"))
            .and_then(|r| r)
            {
                eprintln!("[omlx] Failed to mark serving history verified: {e}");
            }
            return;
        }
        tokio::time::sleep(OMLX_HEALTHCHECK_INTERVAL).await;
    }
}

/// Checks the target's paths, options and port **before** stopping the managed oMLX process, and
/// restarts the config it stopped if the target does not come up (`replace_running_config`).
pub(crate) async fn revert_omlx_serving_config(
    app: tauri::AppHandle,
    config: RuntimeLaunchConfig,
) -> Result<String, String> {
    let app = &app;
    let state = app.state::<LocalInferenceState>();
    let _lifecycle = state.claim_lifecycle()?;
    let current = managed_process(&state)?.map(|process| process.config);
    let current_port = current.as_ref().map(|c| c.port);
    let (running, wanted) = (current.clone(), config.clone());
    replace_running_config(
        current,
        config,
        async {
            build_omlx_command(&wanted).await?;
            if let Some(running) = &running {
                build_omlx_command(running).await.map_err(|e| {
                    format!("The running oMLX configuration could not be restored if the selected one fails, so nothing was stopped: {e}")
                })?;
            }
            if current_port != Some(wanted.port) && !is_port_free(wanted.port) {
                return Err(format!("Port {} is already in use.", wanted.port));
            }
            Ok(())
        },
        async {
            stop_runtime(&state, OMLX_STOP_WINDOW).await?;
            Ok(())
        },
        |config| async move {
            let state = app.state::<LocalInferenceState>();
            let process = start_runtime(app.clone(), config, &state).await?;
            let started = format!(
                "oMLX started at {} (PID {}).",
                process.endpoint, process.pid
            );
            let endpoint = process.endpoint.as_str();
            settle_after_start(started, OMLX_SETTLE_WINDOW, || async {
                let state = app.state::<LocalInferenceState>();
                if managed_process(&state)?.is_none() {
                    return Err("The oMLX process exited. See ~/.kubemetal/logs/omlx.log.".into());
                }
                let health = loopback_http_request(endpoint, "GET", "/health", None, None).await;
                Ok(health.is_ok_and(|response| response.status == 200))
            })
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_mark_omlx_verified_requires_matching_pid_and_http_200() {
        assert!(should_mark_omlx_verified(Some(42), 42, Some(200)));
        assert!(!should_mark_omlx_verified(Some(99), 42, Some(200)));
        assert!(!should_mark_omlx_verified(None, 42, Some(200)));
        assert!(!should_mark_omlx_verified(Some(42), 42, Some(503)));
        assert!(!should_mark_omlx_verified(Some(42), 42, Some(204)));
        assert!(!should_mark_omlx_verified(Some(42), 42, None));
    }

    #[test]
    fn one_reservation_covers_start_stop_and_revert() {
        let state = LocalInferenceState::default();
        let guard = state.claim_lifecycle().expect("first claim should succeed");
        let err = state
            .claim_lifecycle()
            .expect_err("overlap must be refused");
        assert!(err.contains("already in progress"));
        drop(guard);
        assert!(state.claim_lifecycle().is_ok());
    }

    /// A stand-in for oMLX that needs `drain` seconds to exit after SIGTERM.
    async fn managed_slow_exit(drain: u32) -> LocalInferenceState {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let script =
            format!("trap 'sleep {drain}; exit 0' TERM; echo r; while :; do sleep 0.05; done");
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = BufReader::new(child.stdout.take().unwrap()).lines();
        ready.next_line().await.unwrap();
        let state = LocalInferenceState::default();
        *state.managed.lock().unwrap() = Some(ManagedRuntimeProcess {
            runtime: LocalInferenceRuntimeKind::Omlx,
            pid: child.id().unwrap(),
            endpoint: "http://127.0.0.1:8000".into(),
            running: true,
            started_at_epoch_ms: 0,
            config: serde_json::from_value(serde_json::json!({
                "runtime": "omlx", "port": 8000, "cache_enabled": false
            }))
            .unwrap(),
            config_fingerprint: String::new(),
        });
        tokio::spawn(async move { child.wait().await });
        state
    }

    /// #58: oMLX's own drain is 5 s plus teardown, so a stop that gives up at 5 s reports a
    /// running server that then dies.
    #[tokio::test]
    async fn revert_waits_out_a_slow_shutdown_and_starts_the_target() {
        let state = managed_slow_exit(6).await;
        let result = replace_running_config(
            Some("old"),
            "target",
            async { Ok(()) },
            async { stop_runtime(&state, OMLX_STOP_WINDOW).await.map(|_| ()) },
            |config| async move { Ok(format!("{config} started")) },
        )
        .await;
        assert_eq!(result, Ok("target started".into()));
        assert!(managed_process(&state).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_shutdown_past_the_window_is_reported_as_stopping() {
        let state = managed_slow_exit(1).await;
        let err = stop_runtime(&state, Duration::ZERO).await.unwrap_err();
        assert!(err.contains("still shutting down"), "{err}");
        assert!(state.stopping_pid.lock().unwrap().is_some());
    }

    #[test]
    fn poisoned_managed_lock_fails_closed() {
        let state = std::sync::Arc::new(LocalInferenceState::default());
        let clone = state.clone();
        let _ = std::panic::catch_unwind(move || {
            let _lock = clone.managed.lock().unwrap();
            panic!("force poison");
        });
        assert!(managed_process(&state).is_err());
    }
}
