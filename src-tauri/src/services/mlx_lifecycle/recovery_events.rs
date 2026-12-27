//! 복구 경로의 가드레일 이벤트 판정(GitHub #13 AC11).
//!
//! pause/resume/wake 외의 복구 전환 — 고아 프로세스 종료, MLflow KILLED 수렴, 사용자가
//! 요청하지 않은 학습 프로세스 종료 — 도 `record_guardrail_event`로 correlation_id를 받는다.
//! 무엇을 기록할지는 여기의 순수 함수가 정하고, 앱 핸들이 필요한 기록은 호출부가 한다.
//! `details`에는 관측한 값만 담는다(D22) — 없는 exit code·run id를 지어내지 않는다.
//! 형식은 `key=value, key=value`이고, 자유 텍스트인 `error=`는 언제나 **마지막** 필드다 —
//! 오류 문구에 쉼표가 있어도 첫 `error=` 뒤 전체를 오류로 읽으면 된다.

use std::process::ExitStatus;

use super::MlflowRunReconciliation;

/// 기록 대기 중인 이벤트. correlation_id와 timestamp는 `record`가 발급한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEvent {
    pub action: &'static str,
    pub reason: &'static str,
    pub pid: Option<u32>,
    pub details: String,
}

impl RecoveryEvent {
    pub fn record<R: tauri::Runtime>(
        self,
        app: &tauri::AppHandle<R>,
    ) -> crate::commands::guardrails::GuardrailEvent {
        crate::commands::guardrails::record_guardrail_event(
            app,
            self.action,
            self.reason,
            self.pid,
            Some(self.details),
        )
    }
}

/// 고아 MLX 프로세스 종료 시도(`terminate_pid` 호출부터)의 결과. `terminate_pid` 자체의
/// 거부(시작 시각 불일치, 잘못된 pid, 그룹 조회 실패)는 시그널 전이어도 실패로 기록된다.
/// 그 앞 재스캔 단계의 거부(고아가 아님, 레거시 marker)는 이벤트가 아니다.
pub fn orphan_termination_event(
    pid: u32,
    kind: &str,
    start_time: u64,
    outcome: &Result<(), String>,
) -> RecoveryEvent {
    match outcome {
        Ok(()) => RecoveryEvent {
            action: "reconcile",
            reason: "orphan_terminated",
            pid: Some(pid),
            details: format!("kind={kind}, start_time={start_time}"),
        },
        Err(error) => RecoveryEvent {
            action: "reconcile",
            reason: "orphan_termination_failed",
            pid: Some(pid),
            details: format!("kind={kind}, start_time={start_time}, error={error}"),
        },
    }
}

/// MLflow run 수렴 결과(`KILLED` 또는 `FAILED`). 성공은 적용한 `end_time`과 그 근거를 남긴다(D69). 실패한 갱신은 실패로 기록한다 — 수렴된 것으로 보이면
/// MLflow에 RUNNING으로 남은 run을 사용자가 정리할 단서가 사라진다(D22).
/// `cause`는 같은 종료를 기록한 `unexpected_exit`/`setup_failed` 이벤트의 correlation_id다.
pub fn mlflow_reconciliation_event(
    pid: Option<u32>,
    reconciliation: &MlflowRunReconciliation,
    cause: Option<&str>,
    outcome: &Result<(i64, &str), String>,
) -> RecoveryEvent {
    let mut details = format!(
        "run_id={}, status={}",
        reconciliation.run_id, reconciliation.status
    );
    if let Some(cause) = cause {
        details.push_str(&format!(", cause={cause}"));
    }
    match outcome {
        Ok((end_time, source)) => RecoveryEvent {
            action: "reconcile",
            reason: if reconciliation.status == "FAILED" {
                "mlflow_run_failed"
            } else {
                "mlflow_run_killed"
            },
            pid,
            details: format!("{details}, end_time={end_time}, end_time_source={source}"),
        },
        Err(error) => RecoveryEvent {
            action: "reconcile",
            reason: "mlflow_reconcile_failed",
            pid,
            details: format!("{details}, error={error}"),
        },
    }
}

/// 사용자가 요청하지 않은 학습 프로세스 종료(시그널 사망 또는 non-zero exit).
///
/// - `user_stopped`: `kill_mlx_process`가 시그널 전에 남긴 중지 의도(stop flag 또는 슬롯의
///   `stopping`, D68). 사용자 중지는 충돌처럼 보이면 안 되므로 이벤트를 만들지 않는다.
/// - `setup_error`: spawn 직후 준비(`mark_running`)가 실패하면 `run_mlx_finetune`이 직접
///   SIGTERM을 보내거나(시작 시각을 알 때) 결과 승격을 거부한다. 앱이 시작한 종료이므로
///   `unexpected_exit`(signal=15만 남아 원인이 가려진다)가 아니라 `setup_failed`로, 관측한
///   준비 오류를 함께 남긴다. exit 0이거나 `wait()`가 실패해도 승격 거부는 일어났으므로 기록한다.
/// - 그 외 exit 0은 정상 종료이고, `wait()` 실패는 종료 증거가 없으므로 둘 다 이벤트가 아니다.
pub fn unexpected_exit_event(
    pid: u32,
    user_stopped: bool,
    exit: Option<&ExitStatus>,
    run_id: Option<&str>,
    setup_error: Option<&str>,
    wrapper_error: Option<&str>,
) -> Option<RecoveryEvent> {
    if user_stopped {
        return None;
    }
    let mut fields = Vec::new();
    if let Some(status) = exit {
        if !status.success() || setup_error.is_some() {
            fields.push(match (status.code(), exit_signal(status)) {
                (Some(code), _) => format!("exit_code={code}"),
                (None, Some(signal)) => format!("signal={signal}"),
                (None, None) => format!("exit={status}"),
            });
        }
    }
    let (reason, error) = match setup_error {
        Some(error) => ("setup_failed", Some(error)),
        None if exit.is_some_and(|status| !status.success()) => ("unexpected_exit", wrapper_error),
        None => return None,
    };
    if let Some(run_id) = run_id {
        fields.push(format!("run_id={run_id}"));
    }
    if let Some(error) = error {
        fields.push(format!("error={error}"));
    }
    Some(RecoveryEvent {
        action: "reconcile",
        reason,
        pid: Some(pid),
        details: fields.join(", "),
    })
}

/// 서빙 워치독 상태 전이(`serving_unresponsive` / `serving_recovered`, D62).
/// `serving_recovered`의 `consecutive_failures`는 복구 직전까지 누적된 연속 실패 횟수다.
pub fn serving_watchdog_event(
    pid: u32,
    port: u16,
    unresponsive: bool,
    consecutive_failures: u32,
    probe_result: &str,
) -> RecoveryEvent {
    RecoveryEvent {
        action: "reconcile",
        reason: if unresponsive {
            "serving_unresponsive"
        } else {
            "serving_recovered"
        },
        pid: Some(pid),
        details: format!(
            "port={port}, consecutive_failures={consecutive_failures}, probe_result={probe_result}"
        ),
    }
}

fn exit_signal(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(status)
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn reconciliation() -> MlflowRunReconciliation {
        MlflowRunReconciliation {
            run_id: "run-1".into(),
            status: "KILLED",
        }
    }

    #[test]
    fn orphan_success_and_failure_are_distinct_reasons() {
        let ok = orphan_termination_event(7, "training", 1_700, &Ok(()));
        assert_eq!(ok.action, "reconcile");
        assert_eq!(ok.reason, "orphan_terminated");
        assert_eq!(ok.pid, Some(7));
        assert_eq!(ok.details, "kind=training, start_time=1700");

        let failed =
            orphan_termination_event(7, "serving", 1_700, &Err("did not exit within 2.8s".into()));
        assert_eq!(failed.reason, "orphan_termination_failed");
        assert_eq!(
            failed.details,
            "kind=serving, start_time=1700, error=did not exit within 2.8s"
        );
    }

    #[test]
    fn failed_mlflow_update_is_recorded_as_failed_never_converged() {
        let failed = mlflow_reconciliation_event(
            Some(42),
            &reconciliation(),
            None,
            &Err("HTTP 500: x".into()),
        );
        assert_eq!(failed.action, "reconcile");
        assert_eq!(failed.reason, "mlflow_reconcile_failed");
        assert_eq!(failed.pid, Some(42));
        assert_eq!(
            failed.details,
            "run_id=run-1, status=KILLED, error=HTTP 500: x"
        );

        let ok = mlflow_reconciliation_event(
            Some(42),
            &reconciliation(),
            Some("gr-1-2"),
            &Ok((9, "observed_exit")),
        );
        assert_eq!(ok.reason, "mlflow_run_killed");
        assert_eq!(
            ok.details,
            "run_id=run-1, status=KILLED, cause=gr-1-2, end_time=9, end_time_source=observed_exit"
        );
    }

    #[test]
    fn signal_death_without_user_stop_is_unexpected_exit() {
        let sigkill = ExitStatus::from_raw(9);
        let event =
            unexpected_exit_event(42, false, Some(&sigkill), Some("run-1"), None, None).unwrap();
        assert_eq!(event.action, "reconcile");
        assert_eq!(event.reason, "unexpected_exit");
        assert_eq!(event.pid, Some(42));
        assert_eq!(event.details, "signal=9, run_id=run-1");
    }

    #[test]
    fn nonzero_exit_carries_code_and_wrapper_error() {
        let code1 = ExitStatus::from_raw(1 << 8);
        let event =
            unexpected_exit_event(42, false, Some(&code1), None, None, Some("OOM")).unwrap();
        assert_eq!(event.details, "exit_code=1, error=OOM");
    }

    #[test]
    fn user_stop_clean_exit_and_unobserved_exit_produce_no_event() {
        let sigterm = ExitStatus::from_raw(15);
        assert_eq!(
            unexpected_exit_event(42, true, Some(&sigterm), Some("run-1"), None, None),
            None
        );
        let code1 = ExitStatus::from_raw(1 << 8);
        assert_eq!(
            unexpected_exit_event(42, true, Some(&code1), None, None, None),
            None
        );
        let ok = ExitStatus::from_raw(0);
        assert_eq!(
            unexpected_exit_event(42, false, Some(&ok), None, None, None),
            None
        );
        assert_eq!(
            unexpected_exit_event(42, false, None, None, None, None),
            None
        );
    }

    #[test]
    fn app_initiated_setup_failure_stop_is_setup_failed_not_unexpected_exit() {
        let sigterm = ExitStatus::from_raw(15);
        let event = unexpected_exit_event(
            42,
            false,
            Some(&sigterm),
            Some("run-1"),
            Some("attempt.json write failed: disk full, retry"),
            Some("wrapper noise"),
        )
        .unwrap();
        assert_eq!(event.reason, "setup_failed");
        assert_eq!(
            event.details,
            "signal=15, run_id=run-1, error=attempt.json write failed: disk full, retry"
        );
        // Unsignalled child (no start time): exit 0 still had its output refused.
        let ok = ExitStatus::from_raw(0);
        let event = unexpected_exit_event(42, false, Some(&ok), None, Some("e"), None).unwrap();
        assert_eq!(
            (event.reason, event.details.as_str()),
            ("setup_failed", "exit_code=0, error=e")
        );
        let event = unexpected_exit_event(42, false, None, None, Some("e"), None).unwrap();
        assert_eq!(
            (event.reason, event.details.as_str()),
            ("setup_failed", "error=e")
        );
        // A user stop still wins: it is never recorded as a failure.
        assert_eq!(
            unexpected_exit_event(42, true, Some(&sigterm), None, Some("e"), None),
            None
        );
    }

    #[test]
    fn serving_watchdog_unresponsive_and_recovered_events_carry_observed_details() {
        let stalled = serving_watchdog_event(777, 8080, true, 3, "unreachable");
        assert_eq!(stalled.action, "reconcile");
        assert_eq!(stalled.reason, "serving_unresponsive");
        assert_eq!(stalled.pid, Some(777));
        assert_eq!(
            stalled.details,
            "port=8080, consecutive_failures=3, probe_result=unreachable"
        );

        let recovered = serving_watchdog_event(777, 8080, false, 4, "ok");
        assert_eq!(recovered.action, "reconcile");
        assert_eq!(recovered.reason, "serving_recovered");
        assert_eq!(recovered.pid, Some(777));
        assert_eq!(
            recovered.details,
            "port=8080, consecutive_failures=4, probe_result=ok"
        );
    }
}
