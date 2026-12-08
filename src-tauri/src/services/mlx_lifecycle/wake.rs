use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::{Emitter, Manager};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
// D-MLX-WAKE-1 (#13): require a 15s wall/monotonic gap to absorb ordinary clock drift; the cost is a
// short delay after wake, and the interval/threshold can be tuned without touching OS APIs.
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(15);

trait Clock {
    fn wall_time(&self) -> Duration;
    fn monotonic_time(&self) -> Duration;
}

struct SystemClock {
    monotonic_origin: Instant,
}

impl Clock for SystemClock {
    fn wall_time(&self) -> Duration {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    }

    fn monotonic_time(&self) -> Duration {
        self.monotonic_origin.elapsed()
    }
}

/// #13: whether a training slot holding `status` (None = empty slot) has a run whose process
/// a wake could have disturbed. Only a non-terminal run does: a `done`/`error`/`killed` run stays
/// in the slot with a dead pid, and flagging it would tell the user an already-ended job is
/// "not yet confirmed" forever (the pid check can never pass). The terminal set has one
/// definition, `is_non_terminal_training_status` (shared with admission and exit recording).
///
/// Used both when marking after wake and when `get_mlx_status` decides whether a pending flag
/// can clear without a probe (a run that ended since the wake is settled, not unverified).
pub fn training_needs_wake_check(status: Option<&str>) -> bool {
    status.is_some_and(crate::services::mlx_lifecycle::is_non_terminal_training_status)
}

fn detected_sleep(
    clock: &impl Clock,
    previous_wall: &mut Duration,
    previous_monotonic: &mut Duration,
) -> bool {
    let wall = clock.wall_time();
    let monotonic = clock.monotonic_time();
    let wall_delta = wall.saturating_sub(*previous_wall);
    let monotonic_delta = monotonic.saturating_sub(*previous_monotonic);
    *previous_wall = wall;
    *previous_monotonic = monotonic;
    wall_delta.saturating_sub(monotonic_delta) > SLEEP_JUMP_THRESHOLD
}

pub fn spawn_heartbeat(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let clock = SystemClock {
            monotonic_origin: Instant::now(),
        };
        let mut previous_wall = clock.wall_time();
        let mut previous_monotonic = clock.monotonic_time();
        loop {
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            if detected_sleep(&clock, &mut previous_wall, &mut previous_monotonic) {
                let state = app.state::<crate::commands::mlx::MlxState>();
                // A poisoned lock is treated as needing the check — the conservative side.
                let training_active = state
                    .training
                    .lock()
                    .map(|slot| training_needs_wake_check(slot.as_ref().map(|t| t.status.as_str())))
                    .unwrap_or(true);
                // The serving slot needs no status filter: every exit path (run_serving_reader on
                // process exit, stop_model_serving, kill_mlx_process) sets it back to None.
                let serving_active = state
                    .serving
                    .lock()
                    .map(|slot| slot.is_some())
                    .unwrap_or(true);
                if training_active {
                    state
                        .training_needs_reverification
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if serving_active {
                    state
                        .serving_needs_reverification
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                match std::env::var("HOME") {
                    Ok(home) => {
                        let tracked =
                            crate::services::mlx_lifecycle::session::tracked_mlx_pids(&state);
                        if let Ok(tracked) = tracked {
                            match crate::services::mlx_lifecycle::scan_orphaned_mlx_processes(
                                &crate::services::mlx_lifecycle::marker_dir(std::path::Path::new(
                                    &home,
                                )),
                                &tracked,
                            )
                            .await
                            {
                                Ok(scan) => {
                                    eprintln!("[mlx] Wake reconciliation observed {} orphan candidates and {} unreadable markers", scan.orphans.len(), scan.unreadable.len());
                                    crate::commands::guardrails::record_guardrail_event(
                                        &app,
                                        "reconcile",
                                        "wake",
                                        None,
                                        Some(format!(
                                            "orphans={}, unreadable={}",
                                            scan.orphans.len(),
                                            scan.unreadable.len()
                                        )),
                                    );
                                }
                                Err(error) => {
                                    eprintln!("[mlx] Wake reconciliation failed: {error}");
                                    crate::commands::guardrails::record_guardrail_event(
                                        &app,
                                        "reconcile",
                                        "wake_error",
                                        None,
                                        Some(format!("error={error}")),
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("[mlx] Wake reconciliation cannot determine HOME: {error}");
                        crate::commands::guardrails::record_guardrail_event(
                            &app,
                            "reconcile",
                            "wake_error",
                            None,
                            Some(format!("no_home={error}")),
                        );
                    }
                }
                if let Err(error) = app.emit("mlx-lifecycle-wake", ()) {
                    eprintln!("[mlx] Failed to emit wake lifecycle event: {error}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeClock {
        wall: Duration,
        monotonic: Duration,
    }

    impl Clock for FakeClock {
        fn wall_time(&self) -> Duration {
            self.wall
        }
        fn monotonic_time(&self) -> Duration {
            self.monotonic
        }
    }

    #[test]
    fn ended_training_runs_never_need_a_wake_check() {
        for status in ["done", "error", "killed"] {
            assert!(!training_needs_wake_check(Some(status)), "{status}");
        }
        assert!(!training_needs_wake_check(None));
    }

    #[test]
    fn active_training_runs_need_a_wake_check() {
        for status in [
            "running",
            "paused",
            "paused_memory_pressure",
            "paused_battery",
            "paused_thermal",
        ] {
            assert!(training_needs_wake_check(Some(status)), "{status}");
        }
    }

    #[test]
    fn wake_check_covers_exactly_the_non_terminal_statuses() {
        use crate::services::mlx_lifecycle::admission::{TrainingStatusClass, TRAINING_STATUSES};
        for (status, class) in TRAINING_STATUSES {
            assert_eq!(
                training_needs_wake_check(Some(status)),
                *class == TrainingStatusClass::NonTerminal,
                "{status}"
            );
        }
    }

    #[test]
    fn detects_wall_clock_jump_without_matching_monotonic_progress() {
        let before = FakeClock {
            wall: Duration::from_secs(100),
            monotonic: Duration::from_secs(50),
        };
        let after = FakeClock {
            wall: Duration::from_secs(160),
            monotonic: Duration::from_secs(55),
        };
        let mut wall = before.wall_time();
        let mut monotonic = before.monotonic_time();
        assert!(detected_sleep(&after, &mut wall, &mut monotonic));
    }

    #[test]
    fn ordinary_clock_drift_does_not_look_like_sleep() {
        let before = FakeClock {
            wall: Duration::from_secs(100),
            monotonic: Duration::from_secs(50),
        };
        let after = FakeClock {
            wall: Duration::from_secs(106),
            monotonic: Duration::from_secs(55),
        };
        let mut wall = before.wall_time();
        let mut monotonic = before.monotonic_time();
        assert!(!detected_sleep(&after, &mut wall, &mut monotonic));
    }
}
