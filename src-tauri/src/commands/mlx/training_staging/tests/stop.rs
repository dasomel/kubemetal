//! D68: a run is over only when its process is known to be gone.
use super::*;
use crate::commands::guardrails::{guardrail_step, GuardrailStep};

fn status(state: &MlxState) -> String {
    state
        .training
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .status
        .clone()
}

fn stop_error(state: &MlxState) -> Option<String> {
    let slot = state.training.lock().unwrap();
    slot.as_ref().unwrap().stop_error.clone()
}

fn start_refused(state: &MlxState) -> bool {
    let slot = state.training.lock().unwrap();
    super::super::super::refuse_occupied_training_slot(slot.as_ref()).is_err()
}

fn failure(signal_sent: bool) -> Result<(), StopFailure> {
    Err(StopFailure {
        signal_sent,
        message: "injected stop failure".into(),
    })
}

#[tokio::test]
async fn start_is_refused_and_the_guardrail_stays_alive_while_stopping() {
    let home = TempHome::new();
    let (state, _attempt) = ready(&home);
    stop(&state, 42, || false, async {
        assert_eq!(status(&state), "stopping");
        assert!(start_refused(&state));
        assert_eq!(guardrail_step(&status(&state)), GuardrailStep::Wait);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(status(&state), "killed");
    assert!(!start_refused(&state));
    assert_eq!(guardrail_step(&status(&state)), GuardrailStep::Exit);
}

#[tokio::test]
async fn failed_stop_keeps_the_run_watched_and_a_retry_succeeds() {
    for signal_sent in [false, true] {
        let home = TempHome::new();
        let (state, _attempt) = ready(&home);
        let result = stop(&state, 42, || false, async { failure(signal_sent) }).await;
        assert_eq!(result, Err("injected stop failure".into()));
        assert_eq!(status(&state), "running");
        assert!(start_refused(&state));
        assert_eq!(guardrail_step(&status(&state)), GuardrailStep::Check);
        assert!(stop_error(&state)
            .unwrap()
            .contains("injected stop failure"));
        assert!(active_stop(&state).load(Ordering::SeqCst));

        stop(&state, 42, || false, async { Ok(()) }).await.unwrap();
        assert_eq!(status(&state), "killed");
        assert_eq!(stop_error(&state), None);
    }
}

#[tokio::test]
async fn a_paused_run_whose_stop_fails_reports_the_state_it_is_really_in() {
    // Without a signal it is still stopped by SIGSTOP; after SIGTERM + SIGCONT it runs.
    for (signal_sent, expected) in [(false, "paused_thermal"), (true, "running")] {
        let home = TempHome::new();
        let (state, _attempt) = ready(&home);
        state.training.lock().unwrap().as_mut().unwrap().status = "paused_thermal".into();
        stop(&state, 42, || false, async { failure(signal_sent) })
            .await
            .unwrap_err();
        assert_eq!(status(&state), expected);
    }
}

/// Once a stop was accepted, no later failure makes the run promotable again, whether or
/// not that failure delivered a signal.
#[tokio::test]
async fn a_failed_stop_is_never_promoted() {
    for failures in [&[true][..], &[false], &[true, false]] {
        let home = TempHome::new();
        let (state, mut attempt) = ready(&home);
        let stopped = active_stop(&state);
        for signal_sent in failures {
            stop(&state, 42, || false, async { failure(*signal_sent) })
                .await
                .unwrap_err();
        }
        let outcome = done(&attempt, 0);
        finalize(&state, &mut attempt, &stopped, outcome).unwrap();
        assert_failed(&state, &attempt, AttemptState::Killed);
        assert_eq!(stop_error(&state), None);
    }
}

/// D45: a stop that arrives after the run finished does not reach it.
#[tokio::test]
async fn a_stop_after_the_run_finished_leaves_it_to_be_promoted() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let stopped = active_stop(&state);
    let stopped_something = stop(&state, 42, || true, async { panic!("signaled") })
        .await
        .unwrap();
    assert!(!stopped_something);
    let outcome = done(&attempt, 0);
    finalize(&state, &mut attempt, &stopped, outcome).unwrap();
    assert_eq!(status(&state), "done");
    assert_eq!(persisted(&attempt), AttemptState::Promoted);
}

#[tokio::test]
async fn a_run_that_exits_after_a_failed_stop_ends_killed_on_retry() {
    let home = TempHome::new();
    let (state, _attempt) = ready(&home);
    stop(&state, 42, || false, async { failure(true) })
        .await
        .unwrap_err();
    let stopped_something = stop(&state, 42, || true, async { Ok(()) }).await.unwrap();
    assert!(stopped_something);
    assert_eq!(status(&state), "killed");
}

/// The reader sees the exit while the stop is still waiting: "killed", never "error",
/// and a stop that then reports a failure is still a success.
#[tokio::test]
async fn an_exit_observed_during_the_stop_is_killed_not_error() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let stopped = active_stop(&state);
    let outcome = done(&attempt, 1);
    stop(&state, 42, || false, async {
        finalize(&state, &mut attempt, &stopped, outcome).unwrap();
        failure(true)
    })
    .await
    .unwrap();
    assert_failed(&state, &attempt, AttemptState::Killed);
    assert_eq!(stop_error(&state), None);
}

#[tokio::test]
async fn a_second_stop_is_refused_while_the_first_is_in_flight() {
    let home = TempHome::new();
    let (state, _attempt) = ready(&home);
    stop(&state, 42, || false, async {
        let second = stop(&state, 42, || false, async {
            panic!("second stop signaled")
        })
        .await;
        assert!(second.unwrap_err().contains("already in progress"));
        failure(false)
    })
    .await
    .unwrap_err();
    assert_eq!(status(&state), "running");
}

#[tokio::test]
async fn stopping_an_ended_run_signals_nothing() {
    let home = TempHome::new();
    let (state, _attempt) = ready(&home);
    for ended in ["done", "error", "killed"] {
        state.training.lock().unwrap().as_mut().unwrap().status = ended.into();
        stop(&state, 42, || false, async {
            panic!("signaled an ended run")
        })
        .await
        .unwrap();
        assert_eq!(status(&state), ended);
    }
}

/// The usual order: the stop confirms the exit first, the reader finalizes afterwards. The
/// MLflow KILLED update is still requested, once, and a user stop is not a crash.
#[tokio::test]
async fn a_stopped_run_is_still_reconciled_by_the_reader() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let stopped = active_stop(&state);
    state
        .training
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .mlflow_run_id = Some("run-1".into());
    stop(&state, 42, || false, async { Ok(()) }).await.unwrap();
    let mut outcome = done(&attempt, 0);
    outcome.report = CompletionReport::default();
    outcome.exit = Ok(ExitStatus::from_raw(libc::SIGTERM));
    let result = finalize(&state, &mut attempt, &stopped, outcome).unwrap();
    assert_eq!(result.reconciliation.unwrap().run_id, "run-1");
    assert!(result.exit_event.is_none());
    assert_failed(&state, &attempt, AttemptState::Killed);
}

/// Whether a stop reaches the run is decided at one moment, under the slot lock: a run that
/// exits right after it was accepted is still "killed", not promoted.
#[tokio::test]
async fn the_stop_is_accepted_or_not_while_the_slot_is_locked() {
    let home = TempHome::new();
    let (state, mut attempt) = ready(&home);
    let stopped = active_stop(&state);
    let finished = || {
        assert!(state.training.try_lock().is_err(), "slot not locked");
        false
    };
    stop(&state, 42, finished, async { Ok(()) }).await.unwrap();
    let outcome = done(&attempt, 0);
    finalize(&state, &mut attempt, &stopped, outcome).unwrap();
    assert_failed(&state, &attempt, AttemptState::Killed);
}
