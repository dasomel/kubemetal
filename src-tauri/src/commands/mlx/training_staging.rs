//! D45 training completion boundary. Filesystem work runs on spawn_blocking;
//! the child report is evidence, never authority to publish a checkpoint.
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{MlxState, StopFailure, TrainingStatus};
use crate::services::adapter_staging::{self, Attempt, AttemptState, AttemptSummary};
use crate::services::mlx_lifecycle::{
    self, recovery_events, MlflowRunReconciliation, RecoveryEvent,
};
use crate::services::process::{child_state, process_group_is_empty, ChildState};

#[derive(Default)]
pub(super) struct CompletionReport {
    path: Option<String>,
    error: Option<String>,
    terminal: bool,
}

/// Same bound as the stderr fallback (`collect_stderr`), cut on a char boundary: the
/// wrapper's message is untrusted and reaches the UI.
const MAX_ERROR_BYTES: usize = 4000;

fn cap_error(message: &str) -> String {
    let mut end = message.len().min(MAX_ERROR_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].into()
}

impl CompletionReport {
    pub(super) fn observe(&mut self, event: &Value, expected: &Path) {
        match event.get("type").and_then(Value::as_str) {
            Some("done") => {
                self.terminal = true;
                let path = event.get("adapter_path").and_then(Value::as_str);
                if path.is_none() || path != expected.to_str() || self.path.is_some() {
                    self.error =
                        Some("Training reported an unexpected or duplicate output path".into());
                } else {
                    self.path = path.map(str::to_owned);
                }
            }
            Some("error") => {
                self.terminal = true;
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Training wrapper reported an error");
                self.error = Some(cap_error(message));
            }
            _ => {}
        }
    }

    fn matches_expected(&self, expected: &Path) -> bool {
        self.path.is_some() && self.path.as_deref() == expected.to_str()
    }

    pub(super) fn read_error(&mut self, error: String) {
        self.error = Some(error);
    }
}

pub(super) fn apply_event(training: &mut TrainingStatus, value: &Value) {
    // The same child's late run ID is still needed for MLflow kill reconciliation;
    // progress/done must not alter a terminal slot.
    if !mlx_lifecycle::is_non_terminal_training_status(&training.status)
        && value.get("type").and_then(Value::as_str) != Some("mlflow_run_started")
    {
        return;
    }
    match value.get("type").and_then(Value::as_str) {
        Some("progress") => {
            if let Some(i) = value.get("iter").and_then(Value::as_u64) {
                training.current_iter = i as u32;
            }
            if let Some(loss) = value.get("train_loss").and_then(Value::as_f64) {
                training.last_loss = Some(loss);
            }
        }
        Some("done") => {
            // Only finalize may publish done/path; even a valid child report precedes hashing.
            if let Some(loss) = value.get("last_loss").and_then(Value::as_f64) {
                training.last_loss = Some(loss);
            }
        }
        Some("mlflow_run_started") => {
            if let Some(id) = value.get("run_id").and_then(Value::as_str) {
                training.mlflow_run_id = Some(id.into());
            }
        }
        _ => {}
    }
}

/// Records the stop intent and moves the run to the non-terminal "stopping" (D68). Returns
/// the status it had, or `None` when there is nothing to stop: no unfinished run owns `pid`,
/// or `finished` says its processes ended before any stop was accepted.
///
/// `finished` is asked under the slot lock, so this is the one moment that decides: a run
/// with a live process here is stopped and never promoted, even if it exits 0 right after.
pub(super) fn request_stop(
    state: &MlxState,
    pid: u32,
    finished: impl FnOnce() -> bool,
) -> Result<Option<String>, String> {
    let mut slot = state.training.lock().map_err(|e| e.to_string())?;
    let Some(training) = slot
        .as_mut()
        .filter(|t| t.pid == pid && mlx_lifecycle::is_non_terminal_training_status(&t.status))
    else {
        return Ok(None);
    };
    let stop = state.training_stop.lock().map_err(|e| e.to_string())?;
    let intent = stop.as_ref().filter(|(run, _)| *run == pid);
    if finished() && !intent.is_some_and(|(_, stopped)| stopped.load(Ordering::SeqCst)) {
        return Ok(None);
    }
    // Never taken back once accepted, so this run cannot be promoted.
    if let Some((_, stopped)) = intent {
        stopped.store(true, Ordering::SeqCst);
    }
    training.stop_error = None;
    Ok(Some(std::mem::replace(
        &mut training.status,
        "stopping".into(),
    )))
}

/// Stops a tracked training run (D68). `terminate` is lazy: nothing is signaled before the
/// stop intent is recorded. Its `Ok` means the whole group is gone ("killed"); after an
/// `Err` the status says what the run is really doing, and Stop can be tried again.
///
/// `Ok(false)`: the run had already finished before any stop reached it. Nothing is
/// recorded and it completes as usual, including promotion (D45).
pub(super) async fn stop(
    state: &MlxState,
    pid: u32,
    finished: impl FnOnce() -> bool,
    terminate: impl std::future::Future<Output = Result<(), StopFailure>>,
) -> Result<bool, String> {
    let Ok(_one) = state.training_termination.try_lock() else {
        return Err("Stop is already in progress for this run.".into());
    };
    let Some(previous) = request_stop(state, pid, finished)? else {
        return Ok(false);
    };
    let result = terminate.await;
    let mut slot = state.training.lock().map_err(|e| e.to_string())?;
    let unfinished = slot
        .as_mut()
        .filter(|t| t.pid == pid && mlx_lifecycle::is_non_terminal_training_status(&t.status));
    // The reader publishes an outcome only for an empty group: the run is over.
    let Some(training) = unfinished else {
        return Ok(true);
    };
    let Err(failure) = result else {
        training.status = "killed".into();
        return Ok(true);
    };
    // Without its wrapper the run stays "stopping" and belongs to `wait_for_group_end`: the
    // guardrails must not signal what could not be verified.
    if !matches!(child_state(pid), ChildState::Exited(_)) {
        // A delivered group SIGTERM is followed by SIGCONT, so the run is running;
        // without a signal it is still in the state it had.
        training.status = if failure.signal_sent {
            "running".into()
        } else {
            previous
        };
    }
    // Cost of keeping the intent: a run that goes on and completes is not promoted
    // (its staging output is kept).
    training.stop_error = Some(format!(
        "{} This run's output will not be saved, even if it finishes. Press Stop again.",
        failure.message
    ));
    Err(failure.message)
}

/// How long the wrapper's helpers may outlive it before they are treated as survivors.
const SURVIVOR_GRACE: Duration = Duration::from_millis(500);
/// How often a survivor that could not be ended is checked and tried again.
const SURVIVOR_RECHECK: Duration = Duration::from_secs(1);

/// D68: returns the wrapper's exit status once no process of its group is alive. The wrapper
/// is not reaped here, which keeps the group id ours throughout. Survivors live and die with
/// it (D17): verified ones are ended; anything else is never signaled, keeps the run
/// unfinished with a visible error, and is checked until it exits.
pub(super) async fn wait_for_group_end(state: &MlxState, pid: u32) -> std::io::Result<ExitStatus> {
    let exit = wrapper_exit(pid).await;
    let grace = Instant::now() + SURVIVOR_GRACE;
    while !process_group_is_empty(pid) {
        if Instant::now() < grace {
            tokio::time::sleep(super::SIGTERM_POLL_INTERVAL).await;
            continue;
        }
        end_survivors(state, pid).await;
        if !process_group_is_empty(pid) {
            tokio::time::sleep(SURVIVOR_RECHECK).await;
        }
    }
    exit
}

async fn wrapper_exit(pid: u32) -> std::io::Result<ExitStatus> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut child_changed = signal(SignalKind::child()).ok();
    loop {
        match child_state(pid) {
            ChildState::Exited(status) => return Ok(status),
            ChildState::NotOurs => return Err(std::io::Error::from_raw_os_error(libc::ECHILD)),
            ChildState::Running => {}
        }
        // SIGCHLD wakes this at once; the sleep only covers a missing or lost one.
        tokio::select! {
            Some(_) = async { child_changed.as_mut()?.recv().await } => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

async fn end_survivors(state: &MlxState, pid: u32) {
    // Waits for a Stop in flight; it may have ended the group already.
    let _one = state.training_termination.lock().await;
    let update = |error: Option<String>| {
        if let Ok(mut slot) = state.training.lock() {
            if let Some(training) = slot.as_mut().filter(|t| {
                t.pid == pid && mlx_lifecycle::is_non_terminal_training_status(&t.status)
            }) {
                training.status = "stopping".into();
                training.stop_error = error.or(training.stop_error.take());
            }
        }
    };
    if process_group_is_empty(pid) {
        return;
    }
    update(None);
    if let Err(failure) = super::terminate_pid_reporting(pid, true, None).await {
        update(Some(format!(
            "{} The run ends when that process exits.",
            failure.message
        )));
    }
}

pub(super) fn spawn(
    cmd: &mut tokio::process::Command,
    attempt: &Attempt,
) -> Result<tokio::process::Child, String> {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PATH", crate::services::process::augmented_path())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            // D45: only this exclusive attempt is owned. rmdir refuses unexpected content;
            // shared staging parents and all older attempts remain untouched (no TTL).
            if let Err(cleanup) = cleanup_unspawned(attempt) {
                eprintln!("[mlx] {cleanup}");
            }
            format!("Failed to launch fine-tuning process: {e}")
        })
}

fn cleanup_unspawned(attempt: &Attempt) -> Result<(), String> {
    if attempt.record().state != AttemptState::Created {
        return Err("Attempt already started; staging kept".into());
    }
    // D49: a resume snapshot is recovery evidence. Cost: retain a failed attempt;
    // escape hatch: inspect it manually rather than deleting its ownership record.
    let entries = std::fs::read_dir(attempt.dir()).map_err(|e| e.to_string())?;
    for entry in entries {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name != "out" && name != "attempt.json" {
            let mut retained = attempt.clone();
            adapter_staging::transition(&mut retained, AttemptState::Failed)
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
    }
    std::fs::remove_dir(attempt.out_dir()).map_err(|e| format!("Staging out kept: {e}"))?;
    std::fs::remove_file(attempt.dir().join("attempt.json"))
        .map_err(|e| format!("Staging record kept: {e}"))?;
    std::fs::remove_dir(attempt.dir()).map_err(|e| format!("Staging attempt kept: {e}"))
}

pub(super) struct TrainingExit {
    pub pid: u32,
    pub exit: std::io::Result<ExitStatus>,
    pub report: CompletionReport,
    pub stderr: String,
    pub setup_error: Option<String>,
}

/// What finalize decided must still happen outside the blocking task: the MLflow KILLED
/// update (network) and the #13 AC11 recovery events (need the app handle).
#[derive(Debug, Default)]
pub(super) struct FinalizeOutcome {
    pub reconciliation: Option<MlflowRunReconciliation>,
    pub exit_event: Option<RecoveryEvent>,
}

/// Call only once the run's group is empty (`wait_for_group_end`): this hashes the output and
/// publishes the terminal status.
pub(super) fn finalize(
    state: &MlxState,
    attempt: &mut Attempt,
    stopped: &AtomicBool,
    outcome: TrainingExit,
) -> Result<FinalizeOutcome, String> {
    finalize_with(state, attempt, stopped, outcome, &|| {})
}

/// Records the unexpected-exit event first so the MLflow event can cite it as its cause,
/// then applies the KILLED update and records its real outcome — a failed update is
/// recorded as failed, never as converged (D22).
pub(super) async fn settle<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    pid: u32,
    finalized: Result<Result<FinalizeOutcome, String>, tokio::task::JoinError>,
) {
    let outcome = match finalized {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => return eprintln!("[mlx] Failed to finalize staging attempt: {e}"),
        Err(e) => return eprintln!("[mlx] Staging finalization task failed: {e}"),
    };
    let cause = outcome
        .exit_event
        .map(|event| event.record(app).correlation_id);
    if let Some(reconciliation) = outcome.reconciliation {
        let result = mlx_lifecycle::reconcile_mlflow_run(&reconciliation).await;
        if let Err(e) = &result {
            eprintln!(
                "[mlx] MLflow run reconciliation for {} failed: {e}",
                reconciliation.run_id
            );
        }
        recovery_events::mlflow_reconciliation_event(
            pid,
            &reconciliation,
            cause.as_deref(),
            &result,
        )
        .record(app);
    }
}

fn finalize_with(
    state: &MlxState,
    attempt: &mut Attempt,
    stopped: &AtomicBool,
    outcome: TrainingExit,
    before_hashing: &dyn Fn(),
) -> Result<FinalizeOutcome, String> {
    // D45 lock order everywhere: adapter_admission, then training, then training_stop;
    // never admission while holding training. Admission alone serializes promotion against
    // deletion, so it is held across hash/verify/promote. The training slot is read by
    // async commands (status, kill, guardrails), so it is NOT held while hashing: it is
    // taken once to snapshot ownership and once to publish the outcome.
    let admission = state.adapter_admission.lock().map_err(|e| e.to_string())?;
    let (finalized, killed, precheck) = {
        let mut slot = state.training.lock().map_err(|e| e.to_string())?;
        let training = owned_slot(state, &mut slot, stopped, outcome.pid)?;
        let reconciliation = training.as_ref().and_then(|t| {
            mlx_lifecycle::mlflow_reconciliation_decision(
                &t.status,
                Some(t.pid),
                outcome.pid,
                t.mlflow_run_id.as_deref(),
                outcome.report.terminal,
                outcome.exit.as_ref().ok(),
            )
        });
        let killed = stopped.load(Ordering::SeqCst);
        // #13 AC11: same `killed` as the slot outcome, so a user stop never reads as a crash.
        let exit_event = recovery_events::unexpected_exit_event(
            outcome.pid,
            killed,
            outcome.exit.as_ref().ok(),
            training.as_ref().and_then(|t| t.mlflow_run_id.as_deref()),
            outcome.setup_error.as_deref(),
            outcome.report.error.as_deref(),
        );
        let precheck = if killed {
            Err("Training was stopped; staged output kept".to_string())
        } else if training
            .as_ref()
            .is_none_or(|t| !mlx_lifecycle::is_non_terminal_training_status(&t.status))
        {
            Err(training
                .as_ref()
                .and_then(|t| t.error.clone())
                .unwrap_or_else(|| {
                    "Training slot no longer owns this attempt; staged output kept".into()
                }))
        } else {
            Ok(())
        };
        (
            FinalizeOutcome {
                reconciliation,
                exit_event,
            },
            killed,
            precheck,
        )
    };
    let result = precheck.and_then(|()| {
        if let Some(error) = &outcome.setup_error {
            return Err(error.clone());
        }
        match &outcome.exit {
            Ok(status) if status.success() => {}
            // The wrapper's own error event is stdout-only; stderr is the generic fallback.
            Ok(status) => {
                return Err(if let Some(error) = &outcome.report.error {
                    error.clone()
                } else if outcome.stderr.trim().is_empty() {
                    format!("Training process exited abnormally ({status})")
                } else {
                    outcome.stderr.trim().into()
                })
            }
            Err(error) => return Err(format!("Failed to wait for process: {error}")),
        }
        if let Some(error) = &outcome.report.error {
            return Err(error.clone());
        }
        if !outcome.report.matches_expected(&attempt.out_dir()) {
            return Err("Training did not report done for the expected staging output".into());
        }
        before_hashing();
        adapter_staging::transition(attempt, AttemptState::ExitedOk).map_err(|e| e.to_string())?;
        adapter_staging::verify_out(attempt).map_err(|e| e.to_string())?;
        adapter_staging::promote(attempt, &admission).map_err(|e| e.to_string())
    });
    // D22 invariant: the published slot must match attempt.json and the filesystem.
    // `killed` was decided before hashing: this runs only for an empty group (D68), so no
    // stop can be accepted any more (`request_stop`).
    let mut published = None;
    {
        let mut slot = state.training.lock().map_err(|e| e.to_string())?;
        let training = owned_slot(state, &mut slot, stopped, outcome.pid)?;
        if let Some(training) = training {
            let live = mlx_lifecycle::is_non_terminal_training_status(&training.status);
            match &result {
                Ok(promoted) if live => {
                    training.adapter_path =
                        Some(promoted.final_path.to_string_lossy().into_owned());
                    training.error = None;
                    training.stop_error = None;
                    training.status = "done".into();
                    published = Some(());
                }
                Ok(_) => {}
                Err(error) if live || killed => {
                    training.adapter_path = None;
                    training.status = if killed { "killed" } else { "error" }.into();
                    training.error = (!killed).then_some(error.clone());
                    training.stop_error = None;
                }
                Err(_) => {}
            }
        }
    }
    match result {
        Ok(promoted) => {
            if let Some(warning) = promoted.warning {
                eprintln!("[mlx] {warning}");
            }
            if published.is_none() {
                eprintln!("[mlx] Output was promoted but the training slot no longer owns this attempt; slot left unchanged");
            }
        }
        Err(error) => {
            // S1 allows only Running -> Killed; every other state (Created, ExitedOk,
            // Verified, VerifiedUnpromoted) records its failure as Failed.
            let terminal = if killed && attempt.record().state == AttemptState::Running {
                AttemptState::Killed
            } else {
                AttemptState::Failed
            };
            if matches!(
                attempt.record().state,
                AttemptState::Created
                    | AttemptState::Running
                    | AttemptState::ExitedOk
                    | AttemptState::Verified
                    | AttemptState::VerifiedUnpromoted
            ) {
                adapter_staging::transition(attempt, terminal)
                    .map_err(|e| format!("{error}; failed to persist outcome: {e}"))?;
            }
            // Publication failure is failed too; all staging bytes stay protected.
        }
    }
    Ok(finalized)
}

/// The slot, only if it still belongs to this exact attempt. The per-attempt stop object
/// binds ownership: a reused PID alone must not let an older reader rewrite a newer run.
/// This grants no signal authority.
fn owned_slot<'a>(
    state: &MlxState,
    slot: &'a mut Option<TrainingStatus>,
    stopped: &AtomicBool,
    pid: u32,
) -> Result<Option<&'a mut TrainingStatus>, String> {
    let same_attempt = state
        .training_stop
        .lock()
        .map_err(|e| e.to_string())?
        .as_ref()
        .is_some_and(|(p, stop)| *p == pid && std::ptr::eq(stopped, stop.as_ref()));
    Ok(slot.as_mut().filter(|t| t.pid == pid && same_attempt))
}

/// D46: read-only inventory of adapter staging attempts. Never repairs, resumes or deletes;
/// `Unknown` rows are reported as-is. Same root as `run_mlx_finetune` (`~/.kubemetal`).
#[tauri::command]
pub async fn list_adapter_staging() -> Result<Vec<AttemptSummary>, String> {
    let root = super::home_dir()?.join(".kubemetal");
    tokio::task::spawn_blocking(move || adapter_staging::list_attempts(&root))
        .await
        .map_err(|e| format!("Adapter staging listing task failed: {e}"))
}

#[cfg(test)]
mod tests;

/// D49 read-only recorded recovery inventory; start re-verifies the selected snapshot.
#[tauri::command]
pub async fn list_adapter_resume_sources() -> Result<Vec<adapter_staging::ResumeSource>, String> {
    let root = super::home_dir()?.join(".kubemetal");
    tokio::task::spawn_blocking(move || {
        adapter_staging::list_resume_sources(&root).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
