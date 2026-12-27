//! D69: which recorded training runs are over, so their MLflow run may be closed.
use super::*;

/// A training run that is over and reported an MLflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedRun {
    pub run_id: String,
    /// The record says `failed`; every other ended run is closed as killed.
    pub failed: bool,
    pub pid: Option<u32>,
}

/// Whether `id` can be a run id MLflow issued (32 hex digits as of 3.14). It reaches a
/// process argument and event texts, so anything else is dropped where it enters.
pub fn valid_mlflow_run_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Writes the run id the wrapper reported into the attempt's record.
pub fn record_mlflow_run(attempt: &mut Attempt, run_id: &str) -> Result<()> {
    if !valid_mlflow_run_id(run_id) {
        return other("Invalid MLflow run id");
    }
    persist(attempt, |r| r.mlflow_run_id = Some(run_id.into()))
}

/// Read-only. Anything unreadable or not proven over is left out.
pub fn list_ended_mlflow_runs(root: &Path) -> Result<Vec<EndedRun>> {
    let staging = staging_root(root);
    if matches!(fs::symlink_metadata(&staging), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Ok(Vec::new());
    }
    ensure_real_dir(&staging, false)?;
    let mut ended = Vec::new();
    for entry in fs::read_dir(&staging).map_err(|e| io_err("Failed to read", &staging, e))? {
        let dir = entry
            .map_err(|e| io_err("Failed to read entry in", &staging, e))?
            .path();
        // A record that cannot be read proves nothing about its run.
        let Ok(record) = ensure_real_dir(&dir, false).and_then(|()| read_record(&dir)) else {
            continue;
        };
        let failed = match record.state {
            AttemptState::Failed => true,
            AttemptState::Killed => false,
            // An app that quit or crashed leaves `running`; an unreaped or live wrapper, or
            // a surviving group, is not over.
            AttemptState::Running
                if record
                    .pid
                    .is_some_and(|pid| checkpoints::run_has_ended(pid, record.start_time)) =>
            {
                false
            }
            _ => continue,
        };
        if let Some(run_id) = record.mlflow_run_id {
            if !valid_mlflow_run_id(&run_id) {
                eprintln!(
                    "[mlflow] Attempt {} holds an invalid MLflow run id; left out",
                    record.attempt_id
                );
                continue;
            }
            ended.push(EndedRun {
                run_id,
                failed,
                pid: record.pid,
            });
        }
    }
    Ok(ended)
}
