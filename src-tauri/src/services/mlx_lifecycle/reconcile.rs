//! MLflow run 종료 상태 강제 수렴(Reconciliation) 모듈 (GitHub #13).
//!
//! finetune_wrapper가 SIGTERM/SIGKILL 등으로 자체 종결 이벤트를 남기지 못하고 종료되었을 때,
//! 앱 백엔드가 run_id를 대조하여 MLflow REST API로 상태를 반영한다. 앱이 함께 사라진 경우의
//! 뒤늦은 수렴은 `mlflow_convergence`가 같은 함수로 처리한다 (D69).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// MLflow run 수렴 대상 정보.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlflowRunReconciliation {
    pub run_id: String,
    pub status: &'static str,
}

/// MLflow run 종료 상태 강제 수렴 여부를 판정하는 순수 함수.
///
/// 1. 현재 슬롯의 프로세스 PID와 실제 종료된 PID가 불일치하면 수렴하지 않는다 (새 프로세스 B의 run 오염 방어).
/// 2. wrapper가 이미 terminal 이벤트("done", "error")를 보고했으면 wrapper가 종결했으므로 수렴하지 않는다.
/// 3. run_id가 없으면 수렴하지 않는다 (D22: 없는 run을 지어내지 않음).
/// 4. 시그널로 종료된 경우에만 KILLED로 수렴한다.
pub fn mlflow_reconciliation_decision(
    status: &str,
    current_training_pid: Option<u32>,
    exited_pid: u32,
    run_id: Option<&str>,
    wrapper_reported_terminal: bool,
    exit: Option<&std::process::ExitStatus>,
) -> Option<MlflowRunReconciliation> {
    let _ = status;
    if current_training_pid != Some(exited_pid) {
        return None;
    }
    if wrapper_reported_terminal {
        return None;
    }
    let run_id = run_id?;
    let signaled = exit.is_some_and(|e| {
        #[cfg(unix)]
        {
            std::os::unix::process::ExitStatusExt::signal(e).is_some()
        }
        #[cfg(not(unix))]
        {
            let _ = e;
            false
        }
    });
    if !signaled {
        return None;
    }
    Some(MlflowRunReconciliation {
        run_id: run_id.to_string(),
        status: "KILLED",
    })
}

/// curl 응답 stdout에서 HTTP 상태 코드와 본문을 분리 추출하는 순수 함수.
pub fn parse_curl_http_response(stdout: &str) -> Result<(u16, String), String> {
    let trimmed = stdout.trim_end();
    let (body, status_str) = match trimmed.rfind('\n') {
        Some(idx) => (trimmed[..idx].trim(), trimmed[idx + 1..].trim()),
        None => ("", trimmed),
    };
    let code: u16 = status_str
        .parse()
        .map_err(|_| format!("Invalid or missing HTTP status code: {status_str:?}"))?;
    Ok((code, body.to_string()))
}

/// curl 실행 결과 및 HTTP 응답 상태를 평가하는 순수 함수.
pub fn evaluate_reconciliation_result(
    exit_ok: bool,
    stdout: &str,
    stderr: &str,
) -> Result<(), String> {
    if !exit_ok {
        return Err(format!("curl process failed: {}", stderr.trim()));
    }
    let (code, body) = parse_curl_http_response(stdout)?;
    if (200..=299).contains(&code) {
        Ok(())
    } else {
        // 바이트 슬라이스는 비ASCII 본문(프록시 HTML 등)에서 문자 중간을 잘라 panic한다.
        let snippet = if body.chars().count() > 200 {
            format!("{}...", body.chars().take(200).collect::<String>())
        } else {
            body
        };
        Err(format!("HTTP {code}: {snippet}"))
    }
}

/// What became of one attempt to close a run (D69).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    /// MLflow confirmed the new status.
    Closed { end_time: i64, source: &'static str },
    /// The run was not `RUNNING`; nothing was sent.
    NotRunning,
    /// The server does not know the run.
    Gone,
    /// The run could not be read: no answer.
    Unreachable(String),
    /// The run could not be read: an error, or an answer that is not about this run.
    Unverified(String),
    /// MLflow said `RUNNING`, but it refused or did not confirm the update.
    UpdateFailed(String),
    /// MLflow said `RUNNING`, and no answer to the update arrived.
    UpdateUnanswered(String),
}

/// Largest reply read. A run's `runs/get` holds one latest value per metric key plus its
/// params and tags, far below this; a run over it is left as it is.
const MAX_REPLY_BYTES: &str = "16777216";

enum RequestError {
    NoAnswer(String),
    TooLarge(String),
}

/// One request, as `(status, body, raw stdout)`.
async fn mlflow_request(args: &[&str]) -> Result<(u16, String, String), RequestError> {
    use RequestError::{NoAnswer, TooLarge};
    let mut cmd = crate::services::process::external_command("curl")
        .map_err(|e| NoAnswer(format!("Failed to resolve curl: {e}")))?;
    let out = cmd
        .args([
            "-s",
            "-S",
            "--connect-timeout",
            "3",
            "--max-time",
            "10",
            "--max-filesize",
            MAX_REPLY_BYTES,
            "-w",
            "\n%{http_code}",
        ])
        .args(args)
        .output()
        .await
        .map_err(|e| NoAnswer(format!("Failed to reach MLflow: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let error = format!("curl process failed: {}", stderr.trim());
        // curl's CURLE_FILESIZE_EXCEEDED: this run's reply, not the server, is the problem.
        return Err(match out.status.code() {
            Some(63) => TooLarge(format!("MLflow reply exceeds the size limit: {error}")),
            _ => NoAnswer(error),
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let (code, body) = parse_curl_http_response(&stdout).map_err(NoAnswer)?;
    Ok((code, body, stdout))
}

/// A server's 404 for a run it does not have, as opposed to any other 404.
fn is_unknown_run(code: u16, body: &str) -> bool {
    code == 404 && body.contains("RESOURCE_DOES_NOT_EXIST")
}

/// The last moment the run is known to have been alive.
fn last_evidence(run: &Value) -> Option<(i64, &'static str)> {
    let metric = run["data"]["metrics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|metric| metric["timestamp"].as_i64())
        .max();
    match metric {
        Some(at) => Some((at, "last_metric")),
        None => run["info"]["start_time"]
            .as_i64()
            .map(|at| (at, "run_start")),
    }
}

/// `MlflowRunReconciliation`을 MLflow REST API로 반영한다 (D69).
/// The run is read first and only a `RUNNING` one is updated, so a status that is already
/// final is never overwritten. `observed_end` is when this app saw the exit; without it the
/// end time comes from the run itself, never from the time of this call.
pub async fn reconcile_mlflow_run(
    base_url: &str,
    reconciliation: &MlflowRunReconciliation,
    observed_end: Option<i64>,
) -> CloseOutcome {
    let run_id = reconciliation.run_id.as_str();
    let query = format!("run_id={run_id}");
    let url = format!("{base_url}/api/2.0/mlflow/runs/get");
    let (code, body, stdout) = match mlflow_request(&["-G", "--data-urlencode", &query, &url]).await
    {
        Ok(reply) => reply,
        Err(RequestError::NoAnswer(e)) => return CloseOutcome::Unreachable(e),
        Err(RequestError::TooLarge(e)) => return CloseOutcome::Unverified(e),
    };
    if is_unknown_run(code, &body) {
        return CloseOutcome::Gone;
    }
    if let Err(e) = evaluate_reconciliation_result(true, &stdout, "") {
        return CloseOutcome::Unverified(e);
    }
    let reply: Value = match serde_json::from_str(&body) {
        Ok(reply) => reply,
        Err(e) => return CloseOutcome::Unverified(format!("Unreadable MLflow reply: {e}")),
    };
    let run = &reply["run"];
    if run["info"]["run_id"].as_str() != Some(run_id) {
        return CloseOutcome::Unverified("MLflow did not answer about this run".into());
    }
    // A run the user deleted still reads `RUNNING` and refuses updates.
    if run["info"]["lifecycle_stage"].as_str() == Some("deleted") {
        return CloseOutcome::NotRunning;
    }
    match run["info"]["status"].as_str() {
        Some("RUNNING") => {}
        Some(_) => return CloseOutcome::NotRunning,
        None => return CloseOutcome::Unverified("MLflow reply has no run status".into()),
    }
    let end = observed_end
        .map(|at| (at, "observed_exit"))
        .or_else(|| last_evidence(run));
    let Some((end_time, source)) = end else {
        return CloseOutcome::Unverified("MLflow reply has no time for this run".into());
    };

    let update = serde_json::json!({
        "run_id": run_id,
        "status": reconciliation.status,
        "end_time": end_time,
    })
    .to_string();
    let url = format!("{base_url}/api/2.0/mlflow/runs/update");
    let args = ["-H", "Content-Type: application/json", "-d", &update, &url];
    let (code, body, stdout) = match mlflow_request(&args).await {
        Ok(reply) => reply,
        Err(RequestError::NoAnswer(e)) => return CloseOutcome::UpdateUnanswered(e),
        Err(RequestError::TooLarge(e)) => return CloseOutcome::UpdateFailed(e),
    };
    if is_unknown_run(code, &body) {
        return CloseOutcome::Gone;
    }
    if let Err(e) = evaluate_reconciliation_result(true, &stdout, "") {
        return CloseOutcome::UpdateFailed(e);
    }
    let info = serde_json::from_str::<Value>(&body).unwrap_or_default();
    let info = &info["run_info"];
    if info["run_id"].as_str() != Some(run_id)
        || info["status"].as_str() != Some(reconciliation.status)
    {
        return CloseOutcome::UpdateFailed("MLflow did not confirm the update".into());
    }
    CloseOutcome::Closed { end_time, source }
}
