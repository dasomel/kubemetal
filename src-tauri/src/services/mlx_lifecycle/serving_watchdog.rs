//! Post-ready model serving stall watchdog (notify-only, D62, GitHub #17/#13).
//!
//! `start_model_serving` runs an initial ~60s readiness healthcheck and records
//! `MlxState.last_known_good_serving` once `/v1/models` returns HTTP 200. After that, if the
//! serving process stays alive (`pid_is_alive == true`) while `/v1/models` stops answering, no
//! process exit occurs so `run_serving_reader` never fires.
//!
//! This background task polls `/v1/models` every 15s for the active serving PID once
//! `last_known_good_serving.pid == serving.pid`, skips while another probe is in flight or (for
//! a bounded grace period) while `serving_needs_reverification` is set, and transitions to `unresponsive` only after 3
//! consecutive failures (~45s) while the PID remains alive. On transitions (`unresponsive` /
//! `recovered`) it records a `GuardrailEvent` via `recovery_events` and emits
//! `"mlx-serving-watchdog"`. It never signals, stops, or restarts the serving process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{Emitter, Manager, State};

use crate::commands::mlx::MlxState;
use crate::services::mlx_lifecycle::recovery_events;

pub const SERVING_WATCHDOG_EVENT: &str = "mlx-serving-watchdog";
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);
// D62: 3 consecutive failures at 15s (~45s) absorbs transient slow responses without firing on
// single-request spikes. Cost: up to ~45s detection latency; escape hatch: adjust constant.
pub const UNRESPONSIVE_FAILURE_THRESHOLD: u32 = 3;
// D62: ticks (~45s) to wait for wake reverification before probing anyway. Only a successful
// health check clears that flag, so a server stuck after wake would otherwise never be probed.
const REVERIFICATION_GRACE_TICKS: u32 = 3;

const STATE_IDLE: &str = "idle";
const STATE_STARTING: &str = "starting";
const STATE_HEALTHY: &str = "healthy";
const STATE_UNRESPONSIVE: &str = "unresponsive";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ServingWatchdogStatus {
    pub state: String, // "idle" | "starting" | "healthy" | "unresponsive"
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub consecutive_failures: u32,
    pub last_checked_at: Option<String>,
    pub last_ok_at: Option<String>,
    pub last_error: Option<String>,
}

impl Default for ServingWatchdogStatus {
    fn default() -> Self {
        Self {
            state: STATE_IDLE.to_string(),
            pid: None,
            port: None,
            consecutive_failures: 0,
            last_checked_at: None,
            last_ok_at: None,
            last_error: None,
        }
    }
}

/// Snapshot of the `MlxState` fields the watchdog reads without modifying `commands/mlx.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServingSlotSnapshot {
    pub serving_pid: Option<u32>,
    pub serving_port: Option<u16>,
    pub last_known_good_pid: Option<u32>,
    pub needs_reverification: bool,
}

impl ServingSlotSnapshot {
    pub fn from_mlx_state(state: &MlxState) -> Result<Self, String> {
        let serving = state
            .serving
            .lock()
            .map_err(|e| format!("Failed to read serving state: {e}"))?
            .as_ref()
            .map(|s| (s.pid, s.port));
        let last_known_good_pid = state
            .last_known_good_serving
            .lock()
            .map_err(|e| format!("Failed to read last-known-good serving state: {e}"))?
            .as_ref()
            .map(|s| s.pid);
        let needs_reverification = state.serving_needs_reverification.load(Ordering::SeqCst);
        Ok(Self {
            serving_pid: serving.map(|(pid, _)| pid),
            serving_port: serving.map(|(_, port)| port),
            last_known_good_pid,
            needs_reverification,
        })
    }
}

/// Result of a single `/v1/models` probe plus liveness check for one PID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub pid: u32,
    pub port: u16,
    pub pid_alive: bool,
    /// Raw status returned by `commands::access::check_serving_health` ("ok" | "unreachable").
    pub probe_result: String,
    /// Set when the probe itself could not be run; says nothing about the server.
    pub execution_error: Option<String>,
}

/// Guardrail-worthy watchdog transitions (emitted only on state entry/exit, never every tick).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogTransition {
    Unresponsive {
        pid: u32,
        port: u16,
        consecutive_failures: u32,
        probe_result: String,
    },
    Recovered {
        pid: u32,
        port: u16,
        consecutive_failures: u32,
        probe_result: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDecision {
    pub probe_target: Option<(u32, u16)>,
    pub should_emit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub transition: Option<WatchdogTransition>,
    pub should_emit: bool,
}

fn materially_changed(before: &ServingWatchdogStatus, after: &ServingWatchdogStatus) -> bool {
    before.state != after.state
        || before.pid != after.pid
        || before.port != after.port
        || before.consecutive_failures != after.consecutive_failures
        || before.last_error != after.last_error
}

/// Pure state machine for post-ready serving stall detection. Separated from timers, curl,
/// and `AppHandle` so every transition and guard can be unit-tested deterministically.
#[derive(Debug, Default)]
pub struct WatchdogTracker {
    status: ServingWatchdogStatus,
    reverification_ticks: u32,
}

impl WatchdogTracker {
    pub fn status(&self) -> ServingWatchdogStatus {
        self.status.clone()
    }

    /// Reconciles tracker state with the current `MlxState` serving slot and decides whether
    /// a `/v1/models` probe should run on this tick.
    pub fn sync_slot(&mut self, slot: &ServingSlotSnapshot) -> SyncDecision {
        let before = self.status.clone();

        let Some(pid) = slot.serving_pid else {
            self.status = ServingWatchdogStatus::default();
            return SyncDecision {
                probe_target: None,
                should_emit: materially_changed(&before, &self.status),
            };
        };

        // Placeholder pid 0 (during spawn) or a PID that has not yet passed the initial
        // healthcheck (`last_known_good_serving.pid != serving.pid`): still starting.
        if pid == 0 || slot.last_known_good_pid != Some(pid) {
            let reported_pid = (pid != 0).then_some(pid);
            self.status = ServingWatchdogStatus {
                state: STATE_STARTING.to_string(),
                pid: reported_pid,
                port: slot.serving_port,
                consecutive_failures: 0,
                last_checked_at: None,
                last_ok_at: None,
                last_error: None,
            };
            return SyncDecision {
                probe_target: None,
                should_emit: materially_changed(&before, &self.status),
            };
        }

        let Some(port) = slot.serving_port else {
            self.status = ServingWatchdogStatus::default();
            return SyncDecision {
                probe_target: None,
                should_emit: materially_changed(&before, &self.status),
            };
        };

        // New ready PID/port or first transition out of idle/starting: reset counters cleanly.
        let pid_or_port_changed = self.status.pid != Some(pid) || self.status.port != Some(port);
        if pid_or_port_changed
            || self.status.state == STATE_IDLE
            || self.status.state == STATE_STARTING
        {
            self.status = ServingWatchdogStatus {
                state: STATE_HEALTHY.to_string(),
                pid: Some(pid),
                port: Some(port),
                consecutive_failures: 0,
                last_checked_at: None,
                last_ok_at: None,
                last_error: None,
            };
        }

        // Skip probing while post-wake reverification is pending so wake and watchdog do not
        // race or double-probe a slot whose liveness is not yet confirmed -- but only for the
        // grace period.
        let probe_target = if slot.needs_reverification
            && self.reverification_ticks <= REVERIFICATION_GRACE_TICKS
        {
            None
        } else {
            Some((pid, port))
        };

        SyncDecision {
            probe_target,
            should_emit: materially_changed(&before, &self.status),
        }
    }

    /// `sync_slot` for the periodic loop only: it alone advances the reverification grace
    /// period, so status reads and in-flight probe results cannot shorten it.
    pub fn begin_tick(&mut self, slot: &ServingSlotSnapshot) -> SyncDecision {
        self.reverification_ticks = if slot.needs_reverification {
            self.reverification_ticks.saturating_add(1)
        } else {
            0
        };
        self.sync_slot(slot)
    }

    /// Called by the wake heartbeat. Failures seen before sleep do not carry over, but an
    /// already reported stall stays (with its count) until an HTTP 200 clears it.
    pub fn note_wake(&mut self) {
        self.reverification_ticks = 0;
        if self.status.state != STATE_UNRESPONSIVE {
            self.status.consecutive_failures = 0;
            self.status.last_error = None;
        }
    }

    /// Applies one observed probe result against the freshest slot snapshot.
    pub fn record_probe(
        &mut self,
        slot: &ServingSlotSnapshot,
        probe: &ProbeResult,
        now_rfc3339: &str,
    ) -> ProbeOutcome {
        let before = self.status.clone();
        let sync = self.sync_slot(slot);

        // Slot changed, stopped, still starting, or entered wake reverification while the probe
        // was in flight: discard the stale probe result.
        if sync.probe_target != Some((probe.pid, probe.port)) {
            return ProbeOutcome {
                transition: None,
                should_emit: materially_changed(&before, &self.status),
            };
        }

        // Only live processes can stall (`pid_is_alive == true`). A dead process is handled by
        // `run_serving_reader` and must never trigger `unresponsive`.
        if !probe.pid_alive {
            self.status = ServingWatchdogStatus::default();
            return ProbeOutcome {
                transition: None,
                should_emit: materially_changed(&before, &self.status),
            };
        }

        // D22: failing to run the probe is not evidence about the server.
        if let Some(error) = &probe.execution_error {
            self.status.last_error = Some(error.clone());
            return ProbeOutcome {
                transition: None,
                should_emit: materially_changed(&before, &self.status),
            };
        }

        if probe.probe_result == "ok" {
            let was_unresponsive = self.status.state == STATE_UNRESPONSIVE;
            let prior_failures = self.status.consecutive_failures;
            self.status.state = STATE_HEALTHY.to_string();
            self.status.consecutive_failures = 0;
            self.status.last_checked_at = Some(now_rfc3339.to_string());
            self.status.last_ok_at = Some(now_rfc3339.to_string());
            self.status.last_error = None;
            let transition = was_unresponsive.then(|| WatchdogTransition::Recovered {
                pid: probe.pid,
                port: probe.port,
                consecutive_failures: prior_failures,
                probe_result: probe.probe_result.clone(),
            });
            return ProbeOutcome {
                transition,
                should_emit: materially_changed(&before, &self.status),
            };
        }

        let failures = self.status.consecutive_failures.saturating_add(1);
        self.status.consecutive_failures = failures;
        self.status.last_checked_at = Some(now_rfc3339.to_string());
        self.status.last_error = Some(probe.probe_result.clone());

        let transition = if failures >= UNRESPONSIVE_FAILURE_THRESHOLD {
            let entered_unresponsive = self.status.state != STATE_UNRESPONSIVE;
            self.status.state = STATE_UNRESPONSIVE.to_string();
            entered_unresponsive.then(|| WatchdogTransition::Unresponsive {
                pid: probe.pid,
                port: probe.port,
                consecutive_failures: failures,
                probe_result: probe.probe_result.clone(),
            })
        } else {
            self.status.state = STATE_HEALTHY.to_string();
            None
        };

        ProbeOutcome {
            transition,
            should_emit: materially_changed(&before, &self.status),
        }
    }
}

/// RAII guard preventing overlapping watchdog probes if a previous probe is still running.
pub struct ProbeInFlightGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for ProbeInFlightGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
pub struct ServingWatchdogState {
    tracker: Mutex<WatchdogTracker>,
    probe_in_flight: AtomicBool,
}

impl ServingWatchdogState {
    pub fn note_wake(&self) {
        match self.tracker.lock() {
            Ok(mut tracker) => tracker.note_wake(),
            Err(_) => eprintln!("[mlx] Serving watchdog tracker lock poisoned"),
        }
    }

    pub fn try_begin_probe(&self) -> Option<ProbeInFlightGuard<'_>> {
        self.probe_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| ProbeInFlightGuard {
                flag: &self.probe_in_flight,
            })
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

fn current_rfc3339_utc() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Read-only IPC returning the current post-ready serving watchdog status (D62).
/// Syncs the tracker against `MlxState` without running an HTTP probe so recent stops or
/// restarts never display stale stall state from a prior PID.
#[tauri::command]
pub async fn get_serving_watchdog_status(
    mlx_state: State<'_, MlxState>,
    watchdog_state: State<'_, ServingWatchdogState>,
) -> Result<ServingWatchdogStatus, String> {
    let snapshot = ServingSlotSnapshot::from_mlx_state(&mlx_state)?;
    let mut tracker = watchdog_state
        .tracker
        .lock()
        .map_err(|e| format!("Failed to read serving watchdog state: {e}"))?;
    tracker.sync_slot(&snapshot);
    Ok(tracker.status())
}

async fn run_watchdog_tick(app: &tauri::AppHandle) {
    let watchdog_state = app.state::<ServingWatchdogState>();
    let Some(_in_flight_guard) = watchdog_state.try_begin_probe() else {
        return;
    };

    let mlx_state = app.state::<MlxState>();
    let initial_snapshot = match ServingSlotSnapshot::from_mlx_state(&mlx_state) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[mlx] Serving watchdog skipped tick: {error}");
            return;
        }
    };

    let (probe_target, sync_should_emit, sync_status) = {
        let Ok(mut tracker) = watchdog_state.tracker.lock() else {
            eprintln!("[mlx] Serving watchdog tracker lock poisoned");
            return;
        };
        let decision = tracker.begin_tick(&initial_snapshot);
        (
            decision.probe_target,
            decision.should_emit,
            tracker.status(),
        )
    };

    let Some((pid, port)) = probe_target else {
        if sync_should_emit {
            if let Err(error) = app.emit(SERVING_WATCHDOG_EVENT, &sync_status) {
                eprintln!("[mlx] Failed to emit serving watchdog event: {error}");
            }
        }
        return;
    };

    // Check liveness before and after the HTTP probe so a process that died before or during
    // the 2s curl timeout is never reported as a live stall.
    let probe = if !crate::services::process::pid_is_alive(pid) {
        ProbeResult {
            pid,
            port,
            pid_alive: false,
            probe_result: "process_not_alive".to_string(),
            execution_error: None,
        }
    } else {
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let (probe_result, execution_error) =
            match crate::commands::access::probe_serving_health(&base_url).await {
                Ok(result) => (result, None),
                Err(error) => ("probe_not_run".to_string(), Some(error)),
            };
        let pid_alive = crate::services::process::pid_is_alive(pid);
        ProbeResult {
            pid,
            port,
            pid_alive,
            probe_result,
            execution_error,
        }
    };

    let fresh_snapshot = match ServingSlotSnapshot::from_mlx_state(&mlx_state) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[mlx] Serving watchdog failed to re-read serving state: {error}");
            return;
        }
    };

    let now = current_rfc3339_utc();
    let (outcome, updated_status) = {
        let Ok(mut tracker) = watchdog_state.tracker.lock() else {
            eprintln!("[mlx] Serving watchdog tracker lock poisoned");
            return;
        };
        let outcome = tracker.record_probe(&fresh_snapshot, &probe, &now);
        (outcome, tracker.status())
    };

    if let Some(transition) = &outcome.transition {
        let event = match transition {
            WatchdogTransition::Unresponsive {
                pid,
                port,
                consecutive_failures,
                probe_result,
            } => recovery_events::serving_watchdog_event(
                *pid,
                *port,
                true,
                *consecutive_failures,
                probe_result,
            ),
            WatchdogTransition::Recovered {
                pid,
                port,
                consecutive_failures,
                probe_result,
            } => recovery_events::serving_watchdog_event(
                *pid,
                *port,
                false,
                *consecutive_failures,
                probe_result,
            ),
        };
        event.record(app);
    }

    if sync_should_emit || outcome.should_emit || outcome.transition.is_some() {
        if let Err(error) = app.emit(SERVING_WATCHDOG_EVENT, &updated_status) {
            eprintln!("[mlx] Failed to emit serving watchdog event: {error}");
        }
    }
}

/// Spawns the independent notify-only serving watchdog loop (parallel to `wake::spawn_heartbeat`).
pub fn spawn_watchdog(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(WATCHDOG_INTERVAL).await;
            run_watchdog_tick(&app).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_slot(pid: u32, port: u16) -> ServingSlotSnapshot {
        ServingSlotSnapshot {
            serving_pid: Some(pid),
            serving_port: Some(port),
            last_known_good_pid: Some(pid),
            needs_reverification: false,
        }
    }

    fn probe(pid: u32, port: u16, pid_alive: bool, result: &str) -> ProbeResult {
        ProbeResult {
            pid,
            port,
            pid_alive,
            probe_result: result.to_string(),
            execution_error: None,
        }
    }

    #[test]
    fn ignores_serving_while_initial_startup_is_not_yet_ready() {
        let mut tracker = WatchdogTracker::default();
        let starting_no_lkg = ServingSlotSnapshot {
            serving_pid: Some(101),
            serving_port: Some(8080),
            last_known_good_pid: None,
            needs_reverification: false,
        };

        let sync = tracker.sync_slot(&starting_no_lkg);
        assert_eq!(sync.probe_target, None);
        assert_eq!(tracker.status().state, "starting");
        assert_eq!(tracker.status().pid, Some(101));
        assert_eq!(tracker.status().consecutive_failures, 0);

        // Even if a probe result were fed during startup (or while last_known_good belongs to
        // an older PID), it must never count as a stall.
        let starting_old_lkg = ServingSlotSnapshot {
            last_known_good_pid: Some(99),
            ..starting_no_lkg
        };
        let outcome = tracker.record_probe(
            &starting_old_lkg,
            &probe(101, 8080, true, "unreachable"),
            "2026-12-22T00:00:15Z",
        );
        assert_eq!(outcome.transition, None);
        assert_eq!(tracker.status().state, "starting");
        assert_eq!(tracker.status().consecutive_failures, 0);

        // Placeholder pid 0 is never reported as a real PID or probed.
        let placeholder = ServingSlotSnapshot {
            serving_pid: Some(0),
            serving_port: Some(8080),
            last_known_good_pid: Some(0),
            needs_reverification: false,
        };
        assert_eq!(tracker.sync_slot(&placeholder).probe_target, None);
        assert_eq!(tracker.status().state, "starting");
        assert_eq!(tracker.status().pid, None);
    }

    #[test]
    fn two_consecutive_failures_do_not_trigger_unresponsive() {
        let mut tracker = WatchdogTracker::default();
        let slot = ready_slot(200, 8080);

        for (n, ts) in [(1, "2026-12-22T00:00:15Z"), (2, "2026-12-22T00:00:30Z")] {
            let outcome = tracker.record_probe(&slot, &probe(200, 8080, true, "unreachable"), ts);
            assert_eq!(outcome.transition, None);
            assert!(outcome.should_emit);
            let status = tracker.status();
            assert_eq!(status.state, "healthy");
            assert_eq!(status.consecutive_failures, n);
            assert_eq!(status.last_checked_at.as_deref(), Some(ts));
            assert_eq!(status.last_error.as_deref(), Some("unreachable"));
        }

        // An HTTP 200 after 2 transient failures resets the counter without a recovery event.
        let ok = tracker.record_probe(&slot, &probe(200, 8080, true, "ok"), "2026-12-22T00:00:45Z");
        assert_eq!(ok.transition, None);
        assert!(ok.should_emit);
        assert_eq!(tracker.status().state, "healthy");
        assert_eq!(tracker.status().consecutive_failures, 0);
        assert_eq!(tracker.status().last_error, None);
        assert_eq!(
            tracker.status().last_ok_at.as_deref(),
            Some("2026-12-22T00:00:45Z")
        );
    }

    #[test]
    fn three_consecutive_live_failures_transition_to_unresponsive_once_and_recover_on_ok() {
        let mut tracker = WatchdogTracker::default();
        let slot = ready_slot(300, 8081);

        tracker.record_probe(
            &slot,
            &probe(300, 8081, true, "unreachable"),
            "2026-12-22T00:00:15Z",
        );
        tracker.record_probe(
            &slot,
            &probe(300, 8081, true, "unreachable"),
            "2026-12-22T00:00:30Z",
        );

        let third = tracker.record_probe(
            &slot,
            &probe(300, 8081, true, "unreachable"),
            "2026-12-22T00:00:45Z",
        );
        assert_eq!(
            third.transition,
            Some(WatchdogTransition::Unresponsive {
                pid: 300,
                port: 8081,
                consecutive_failures: 3,
                probe_result: "unreachable".to_string(),
            })
        );
        assert!(third.should_emit);
        assert_eq!(tracker.status().state, "unresponsive");
        assert_eq!(tracker.status().consecutive_failures, 3);

        // 4th failure increments the counter for UI visibility without duplicating the guardrail event.
        let fourth = tracker.record_probe(
            &slot,
            &probe(300, 8081, true, "unreachable"),
            "2026-12-22T00:01:00Z",
        );
        assert_eq!(fourth.transition, None);
        assert!(fourth.should_emit);
        assert_eq!(tracker.status().state, "unresponsive");
        assert_eq!(tracker.status().consecutive_failures, 4);

        // HTTP 200 transitions back to healthy and emits Recovered with the ended streak length.
        let recovered =
            tracker.record_probe(&slot, &probe(300, 8081, true, "ok"), "2026-12-22T00:01:15Z");
        assert_eq!(
            recovered.transition,
            Some(WatchdogTransition::Recovered {
                pid: 300,
                port: 8081,
                consecutive_failures: 4,
                probe_result: "ok".to_string(),
            })
        );
        assert!(recovered.should_emit);
        assert_eq!(tracker.status().state, "healthy");
        assert_eq!(tracker.status().consecutive_failures, 0);
        assert_eq!(tracker.status().last_error, None);
        assert_eq!(
            tracker.status().last_ok_at.as_deref(),
            Some("2026-12-22T00:01:15Z")
        );
    }

    #[test]
    fn dead_process_does_not_transition_to_unresponsive() {
        let mut tracker = WatchdogTracker::default();
        let slot = ready_slot(350, 8080);

        tracker.record_probe(
            &slot,
            &probe(350, 8080, true, "unreachable"),
            "2026-12-22T00:00:15Z",
        );
        tracker.record_probe(
            &slot,
            &probe(350, 8080, true, "unreachable"),
            "2026-12-22T00:00:30Z",
        );

        // On the 3rd tick, the process has exited (`pid_alive == false`): reset to idle, no stall.
        let dead = tracker.record_probe(
            &slot,
            &probe(350, 8080, false, "unreachable"),
            "2026-12-22T00:00:45Z",
        );
        assert_eq!(dead.transition, None);
        assert!(dead.should_emit);
        assert_eq!(tracker.status(), ServingWatchdogStatus::default());
    }

    #[test]
    fn resets_on_pid_change_and_serving_stop_and_discards_stale_probes() {
        let mut tracker = WatchdogTracker::default();
        let slot_a = ready_slot(400, 8080);

        for ts in [
            "2026-12-22T00:00:15Z",
            "2026-12-22T00:00:30Z",
            "2026-12-22T00:00:45Z",
        ] {
            tracker.record_probe(&slot_a, &probe(400, 8080, true, "unreachable"), ts);
        }
        assert_eq!(tracker.status().state, "unresponsive");

        // New serving PID starts (not yet ready): resets immediately to starting and ignores
        // any in-flight failure from the previous PID.
        let slot_b_starting = ServingSlotSnapshot {
            serving_pid: Some(401),
            serving_port: Some(8082),
            last_known_good_pid: Some(400),
            needs_reverification: false,
        };
        let stale = tracker.record_probe(
            &slot_b_starting,
            &probe(400, 8080, true, "unreachable"),
            "2026-12-22T00:01:00Z",
        );
        assert_eq!(stale.transition, None);
        assert_eq!(tracker.status().state, "starting");
        assert_eq!(tracker.status().pid, Some(401));
        assert_eq!(tracker.status().port, Some(8082));
        assert_eq!(tracker.status().consecutive_failures, 0);

        // Once PID 401 is ready, a stale probe from PID 400 still cannot poison PID 401.
        let slot_b_ready = ready_slot(401, 8082);
        let stale_after_ready = tracker.record_probe(
            &slot_b_ready,
            &probe(400, 8080, true, "unreachable"),
            "2026-12-22T00:01:15Z",
        );
        assert_eq!(stale_after_ready.transition, None);
        assert_eq!(tracker.status().state, "healthy");
        assert_eq!(tracker.status().pid, Some(401));
        assert_eq!(tracker.status().consecutive_failures, 0);

        // When serving stops completely, tracker returns to idle.
        let stopped = ServingSlotSnapshot::default();
        let sync = tracker.sync_slot(&stopped);
        assert_eq!(sync.probe_target, None);
        assert!(sync.should_emit);
        assert_eq!(tracker.status(), ServingWatchdogStatus::default());
    }

    #[test]
    fn skips_probing_while_serving_needs_reverification() {
        let mut tracker = WatchdogTracker::default();
        let mut slot = ready_slot(500, 8080);

        tracker.record_probe(
            &slot,
            &probe(500, 8080, true, "unreachable"),
            "2026-12-22T00:00:15Z",
        );
        tracker.record_probe(
            &slot,
            &probe(500, 8080, true, "unreachable"),
            "2026-12-22T00:00:30Z",
        );
        assert_eq!(tracker.status().consecutive_failures, 2);

        slot.needs_reverification = true;
        let sync = tracker.sync_slot(&slot);
        assert_eq!(sync.probe_target, None);
        assert!(!sync.should_emit);

        // Even an in-flight probe completing after wake sets the flag must be ignored.
        let skipped = tracker.record_probe(
            &slot,
            &probe(500, 8080, true, "unreachable"),
            "2026-12-22T00:00:45Z",
        );
        assert_eq!(skipped.transition, None);
        assert!(!skipped.should_emit);
        assert_eq!(tracker.status().state, "healthy");
        assert_eq!(tracker.status().consecutive_failures, 2);
    }

    #[test]
    fn probes_after_the_grace_period_even_if_reverification_stays_pending() {
        let mut tracker = WatchdogTracker::default();
        let mut slot = ready_slot(600, 8080);
        tracker.begin_tick(&slot);
        slot.needs_reverification = true;
        tracker.note_wake();

        for _ in 0..3 {
            assert_eq!(tracker.begin_tick(&slot).probe_target, None);
        }
        let mut last = None;
        for _ in 0..3 {
            assert_eq!(tracker.begin_tick(&slot).probe_target, Some((600, 8080)));
            last = tracker
                .record_probe(&slot, &probe(600, 8080, true, "unreachable"), "t")
                .transition;
        }
        assert!(matches!(
            last,
            Some(WatchdogTransition::Unresponsive { .. })
        ));
        assert_eq!(tracker.status().state, "unresponsive");

        // Once the flag clears, a later window gets its own full grace period.
        slot.needs_reverification = false;
        tracker.begin_tick(&slot);
        slot.needs_reverification = true;
        assert_eq!(tracker.begin_tick(&slot).probe_target, None);
    }

    #[test]
    fn wake_resets_the_failure_streak_but_keeps_an_observed_stall() {
        let mut tracker = WatchdogTracker::default();
        let slot = ready_slot(700, 8080);
        let fail = probe(700, 8080, true, "unreachable");

        tracker.record_probe(&slot, &fail, "t1");
        tracker.record_probe(&slot, &fail, "t2");
        tracker.note_wake();
        assert_eq!(tracker.status().consecutive_failures, 0);
        assert_eq!(tracker.status().last_error, None);
        let after = tracker.record_probe(&slot, &fail, "t3");
        assert_eq!(after.transition, None);
        assert_eq!(tracker.status().state, "healthy");

        tracker.record_probe(&slot, &fail, "t4");
        tracker.record_probe(&slot, &fail, "t5");
        tracker.note_wake();
        assert_eq!(tracker.status().state, "unresponsive");
        assert_eq!(tracker.status().consecutive_failures, 3);
        // No duplicate event for the same stall; only a 200 clears it.
        assert_eq!(tracker.record_probe(&slot, &fail, "t6").transition, None);
    }

    #[test]
    fn probe_execution_errors_are_not_counted_as_server_failures() {
        let mut tracker = WatchdogTracker::default();
        let slot = ready_slot(800, 8080);
        tracker.record_probe(&slot, &probe(800, 8080, true, "unreachable"), "t1");

        let broken = ProbeResult {
            execution_error: Some("curl could not run".into()),
            ..probe(800, 8080, true, "unreachable")
        };
        for _ in 0..5 {
            assert_eq!(tracker.record_probe(&slot, &broken, "t2").transition, None);
        }
        assert_eq!(tracker.status().state, "healthy");
        assert_eq!(tracker.status().consecutive_failures, 1);
        assert_eq!(
            tracker.status().last_error.as_deref(),
            Some("curl could not run")
        );
        assert_eq!(tracker.status().last_checked_at.as_deref(), Some("t1"));
    }

    #[test]
    fn in_flight_guard_prevents_overlapping_probes_and_releases_on_drop() {
        let state = ServingWatchdogState::default();
        let first = state.try_begin_probe();
        assert!(first.is_some());
        assert!(state.try_begin_probe().is_none());
        drop(first);
        assert!(state.try_begin_probe().is_some());
    }

    #[test]
    fn snapshot_reads_mlx_state_and_fails_closed_on_poisoned_lock() {
        use crate::commands::mlx::{MlxRuntime, ServingStatus};
        use std::sync::Arc;

        let state = MlxState::default();
        assert_eq!(
            ServingSlotSnapshot::from_mlx_state(&state).unwrap(),
            ServingSlotSnapshot::default()
        );

        let serving = ServingStatus {
            pid: 9001,
            port: 8084,
            model_path: "/tmp/m".into(),
            adapter_path: None,
            runtime: MlxRuntime::MlxLm,
        };
        *state.serving.lock().unwrap() = Some(serving.clone());
        *state.last_known_good_serving.lock().unwrap() = Some(serving);
        state
            .serving_needs_reverification
            .store(true, Ordering::SeqCst);

        assert_eq!(
            ServingSlotSnapshot::from_mlx_state(&state).unwrap(),
            ServingSlotSnapshot {
                serving_pid: Some(9001),
                serving_port: Some(8084),
                last_known_good_pid: Some(9001),
                needs_reverification: true,
            }
        );

        let poisoned = Arc::new(MlxState::default());
        let clone = Arc::clone(&poisoned);
        let _ = std::thread::spawn(move || {
            let _guard = clone.serving.lock().unwrap();
            panic!("poison serving lock");
        })
        .join();
        assert!(ServingSlotSnapshot::from_mlx_state(&poisoned).is_err());
    }

    #[test]
    fn rfc3339_formatter_handles_epoch_and_modern_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_809), (2026, 12, 22));
        let now = current_rfc3339_utc();
        assert_eq!(now.len(), 20);
        assert!(now.ends_with('Z'));
    }
}
