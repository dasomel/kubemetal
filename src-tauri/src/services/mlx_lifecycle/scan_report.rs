//! Orphan scan that leaves a guardrail event — shared by app startup and wake (GitHub #13).
//!
//! Owner decision (2026-12-08): startup recovery is *display only*. The scan reports what it
//! found through the guardrail event history and the orphan card; it never signals a process.
//! Termination stays the explicit, re-verified `terminate_orphaned_mlx_process` path.

use std::path::Path;

use super::marker::{marker_dir, scan_orphaned_mlx_processes, OrphanScan};

/// Why an orphan scan ran. Each trigger owns one success reason and one failure reason, so
/// the event history can tell a startup finding from a wake finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTrigger {
    Startup,
    Wake,
}

impl ScanTrigger {
    fn reason(self) -> &'static str {
        match self {
            ScanTrigger::Startup => "startup",
            ScanTrigger::Wake => "wake",
        }
    }

    fn error_reason(self) -> &'static str {
        match self {
            ScanTrigger::Startup => "startup_error",
            ScanTrigger::Wake => "wake_error",
        }
    }
}

/// Every way the scan can end, before it becomes an event. D22: each failure keeps its own
/// shape so the history never shows a failed scan as "orphans=0".
#[derive(Debug)]
pub enum ScanOutcome {
    Scanned(OrphanScan),
    NoHome(String),
    TrackedPidsUnavailable(String),
    ScanFailed(String),
}

/// The `(reason, details)` pair recorded for an outcome. Pure, so the mapping is tested
/// without an `AppHandle`.
pub fn scan_event(trigger: ScanTrigger, outcome: &ScanOutcome) -> (&'static str, String) {
    match outcome {
        ScanOutcome::Scanned(scan) => (
            trigger.reason(),
            format!(
                "orphans={}, unreadable={}",
                scan.orphans.len(),
                scan.unreadable.len()
            ),
        ),
        ScanOutcome::NoHome(error) => (trigger.error_reason(), format!("no_home={error}")),
        ScanOutcome::TrackedPidsUnavailable(error) => {
            (trigger.error_reason(), format!("tracked_pids={error}"))
        }
        ScanOutcome::ScanFailed(error) => (trigger.error_reason(), format!("error={error}")),
    }
}

/// Runs the scan against `home`'s marker directory, excluding `tracked` (this session's own
/// processes). The caller resolves HOME and the tracked set so this stays testable.
pub async fn scan_home(home: &Path, tracked: Result<Vec<u32>, String>) -> ScanOutcome {
    let tracked = match tracked {
        Ok(tracked) => tracked,
        Err(error) => return ScanOutcome::TrackedPidsUnavailable(error),
    };
    match scan_orphaned_mlx_processes(&marker_dir(home), &tracked).await {
        Ok(scan) => ScanOutcome::Scanned(scan),
        Err(error) => ScanOutcome::ScanFailed(error),
    }
}

/// Scans for orphaned MLX processes and records the result as a `reconcile` guardrail event.
pub async fn scan_and_record(app: &tauri::AppHandle, trigger: ScanTrigger) {
    use tauri::Manager;

    let outcome = match std::env::var("HOME") {
        Ok(home) => {
            let state = app.state::<crate::commands::mlx::MlxState>();
            let tracked = super::session::tracked_mlx_pids(&state);
            scan_home(Path::new(&home), tracked).await
        }
        Err(error) => ScanOutcome::NoHome(error.to_string()),
    };
    let (reason, details) = scan_event(trigger, &outcome);
    eprintln!("[mlx] {reason} reconciliation: {details}");
    crate::commands::guardrails::record_guardrail_event(
        app,
        "reconcile",
        reason,
        None,
        Some(details),
    );
}

/// App startup: scan once in the background so a crash or force-quit that left MLX processes
/// running shows up in the event history without the user opening MLX Studio first.
pub fn spawn_startup_scan(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        scan_and_record(&app, ScanTrigger::Startup).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::mlx_lifecycle::marker::{OrphanedProcessInfo, UnreadableMarker};

    fn temp_home(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kubemetal-scan-report-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn scan(orphans: usize, unreadable: usize) -> OrphanScan {
        OrphanScan {
            orphans: (0..orphans)
                .map(|i| OrphanedProcessInfo {
                    pid: 1000 + i as u32,
                    kind: "training".into(),
                    cmdline: "mlx_lm.lora".into(),
                    verified: true,
                    start_time: Some(1),
                })
                .collect(),
            unreadable: (0..unreadable)
                .map(|i| UnreadableMarker {
                    path: format!("/m/{i}"),
                    error: "bad".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn each_trigger_reports_its_own_reasons() {
        let found = ScanOutcome::Scanned(scan(2, 1));
        assert_eq!(
            scan_event(ScanTrigger::Startup, &found),
            ("startup", "orphans=2, unreadable=1".to_string())
        );
        assert_eq!(
            scan_event(ScanTrigger::Wake, &found),
            ("wake", "orphans=2, unreadable=1".to_string())
        );
    }

    #[test]
    fn failures_are_errors_not_an_empty_scan() {
        let cases = [
            (ScanOutcome::NoHome("unset".into()), "no_home=unset"),
            (
                ScanOutcome::TrackedPidsUnavailable("poisoned".into()),
                "tracked_pids=poisoned",
            ),
            (ScanOutcome::ScanFailed("EACCES".into()), "error=EACCES"),
        ];
        for (outcome, details) in cases {
            assert_eq!(
                scan_event(ScanTrigger::Startup, &outcome),
                ("startup_error", details.to_string())
            );
            assert_eq!(scan_event(ScanTrigger::Wake, &outcome).0, "wake_error");
        }
    }

    #[tokio::test]
    async fn missing_marker_dir_is_an_empty_scan() {
        let home = temp_home("missing");
        match scan_home(&home, Ok(Vec::new())).await {
            ScanOutcome::Scanned(scan) => {
                assert!(scan.orphans.is_empty() && scan.unreadable.is_empty())
            }
            other => panic!("expected an empty scan, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A pid that has certainly exited: spawn `true` and reap it.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[tokio::test]
    async fn tracked_pid_failure_skips_the_scan() {
        let home = temp_home("tracked");
        let dir = marker_dir(&home);
        std::fs::create_dir_all(&dir).unwrap();
        let pid = dead_pid();
        let marker = dir.join(format!("training-{pid}.pid"));
        std::fs::write(&marker, pid.to_string()).unwrap();

        // A scan removes a dead pid's marker; skipping leaves it in place.
        assert!(matches!(
            scan_home(&home, Err("poisoned".into())).await,
            ScanOutcome::TrackedPidsUnavailable(e) if e == "poisoned"
        ));
        assert!(
            marker.exists(),
            "the scan must not run without the tracked set"
        );

        assert!(matches!(
            scan_home(&home, Ok(Vec::new())).await,
            ScanOutcome::Scanned(_)
        ));
        assert!(
            !marker.exists(),
            "control: a real scan removes the dead marker"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_marker_dir_is_a_scan_failure() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("unreadable");
        let dir = marker_dir(&home);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores mode bits, so there is nothing to assert when the read still works.
        let readable = std::fs::read_dir(&dir).is_ok();
        let outcome = scan_home(&home, Ok(Vec::new())).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        if !readable {
            assert!(matches!(outcome, ScanOutcome::ScanFailed(_)), "{outcome:?}");
        }
    }
}
