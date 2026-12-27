//! D69 (#377): closes MLflow runs that a quit or crashed app left `RUNNING`.
//!
//! A round runs once at app start and after a port-forward whose MLflow answers; there is no
//! polling and no process is signaled. Nothing is written to `attempt.json` (D46): the next
//! round reads the run's status from MLflow, which shows it is closed.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    reconcile_mlflow_run, recovery_events, CloseOutcome, MlflowRunReconciliation, RecoveryEvent,
};
use crate::services::adapter_staging::{list_ended_mlflow_runs, EndedRun};

#[cfg(test)]
pub(crate) mod tests;

/// One closer at a time in this process. Holds the runs whose failed update was already
/// recorded in this session.
static REPORTED: tokio::sync::Mutex<BTreeSet<String>> =
    tokio::sync::Mutex::const_new(BTreeSet::new());

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Starts a round in the background: neither startup nor port-forwarding waits for MLflow.
pub(crate) fn spawn<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        match std::env::var("HOME") {
            Ok(home) => {
                let root = Path::new(&home).join(".kubemetal");
                let url = crate::services::ports::local_url("mlflow");
                round_at(&app, &root, &url).await;
            }
            Err(e) => eprintln!("[mlflow] Cannot close ended runs, no HOME: {e}"),
        }
    });
}

pub(crate) async fn round_at<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    root: &Path,
    base_url: &str,
) {
    let mut reported = REPORTED.lock().await;
    for event in converge(root, base_url, &mut reported).await {
        event.record(app);
    }
}

/// Returns an event for each run really changed, and for each confirmed-`RUNNING` run whose
/// update failed for the first time.
pub(crate) async fn converge(
    root: &Path,
    base_url: &str,
    reported: &mut BTreeSet<String>,
) -> Vec<RecoveryEvent> {
    let owned = root.to_path_buf();
    let ended = match tokio::task::spawn_blocking(move || list_ended_mlflow_runs(&owned)).await {
        Ok(Ok(ended)) => ended,
        Ok(Err(e)) => {
            eprintln!("[mlflow] Cannot list ended training runs: {e}");
            return Vec::new();
        }
        Err(e) => {
            eprintln!("[mlflow] Listing ended training runs failed: {e}");
            return Vec::new();
        }
    };
    let mut events = Vec::new();
    for EndedRun {
        run_id,
        failed,
        pid,
    } in ended
    {
        let reconciliation = MlflowRunReconciliation {
            run_id,
            status: if failed { "FAILED" } else { "KILLED" },
        };
        let run_id = &reconciliation.run_id;
        let closed = reconcile_mlflow_run(base_url, &reconciliation, None).await;
        // A hanging server would hold the lock for every remaining run.
        let unanswered = matches!(closed, CloseOutcome::UpdateUnanswered(_));
        let outcome = match closed {
            CloseOutcome::Closed { end_time, source } => Ok((end_time, source)),
            CloseOutcome::UpdateFailed(e) | CloseOutcome::UpdateUnanswered(e) => {
                if !reported.insert(run_id.clone()) {
                    eprintln!("[mlflow] Closing run {run_id} failed again: {e}");
                    if unanswered {
                        break;
                    }
                    continue;
                }
                Err(e)
            }
            // Left for the next trigger.
            CloseOutcome::Unreachable(e) => {
                eprintln!("[mlflow] Not reachable, ended runs stay as they are: {e}");
                break;
            }
            CloseOutcome::Unverified(e) => {
                eprintln!("[mlflow] Run {run_id} was not checked: {e}");
                continue;
            }
            CloseOutcome::Gone => {
                eprintln!("[mlflow] The server does not know run {run_id}");
                continue;
            }
            CloseOutcome::NotRunning => continue,
        };
        events.push(recovery_events::mlflow_reconciliation_event(
            pid,
            &reconciliation,
            None,
            &outcome,
        ));
        if unanswered {
            break;
        }
    }
    events
}

/// The exit this session watched. Unlike a round, a run that cannot even be read is recorded
/// as failed (#13 AC11): the user just saw this training end.
pub(crate) async fn close_in_session<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    base_url: &str,
    pid: u32,
    reconciliation: &MlflowRunReconciliation,
    cause: Option<&str>,
    observed_ms: i64,
) {
    let mut reported = REPORTED.lock().await;
    let run_id = &reconciliation.run_id;
    let outcome = match reconcile_mlflow_run(base_url, reconciliation, Some(observed_ms)).await {
        CloseOutcome::Closed { end_time, source } => Ok((end_time, source)),
        CloseOutcome::Unreachable(e)
        | CloseOutcome::Unverified(e)
        | CloseOutcome::UpdateFailed(e)
        | CloseOutcome::UpdateUnanswered(e) => {
            eprintln!("[mlx] MLflow run reconciliation for {run_id} failed: {e}");
            reported.insert(run_id.clone());
            Err(e)
        }
        CloseOutcome::Gone => {
            eprintln!("[mlx] The MLflow server does not know run {run_id}");
            return;
        }
        CloseOutcome::NotRunning => return,
    };
    recovery_events::mlflow_reconciliation_event(Some(pid), reconciliation, cause, &outcome)
        .record(app);
}
