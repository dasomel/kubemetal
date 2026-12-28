//! #400 (D70): the one read of the SeaweedFS S3 credential Secret. It always ends, and says why
//! when it gives no credentials.
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::CredentialItem;
use crate::services::process::{external_command_at, resolve_cli_path};

const SECRET: &str = "seaweedfs-s3-credentials";

/// How long the whole `kubectl` run may take, login plugin included. A screen waits for it, so
/// it is short; a token refresh (seconds) and a few round trips over a slow VPN fit well inside.
/// `--request-timeout` is lower, so an unanswered request is reported by kubectl itself, but it
/// does not bound a login plugin (measured with kubectl 1.38: still running at 40 s with 3 s).
const LIMIT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: &str = "--request-timeout=15s";

/// Why there are no credentials. The frontend translates it (D31): `code` is stable.
#[derive(Debug, serde::Serialize)]
pub(crate) struct SecretError {
    /// "not_found" | "timeout" | "unreachable" | "forbidden" | "unauthorized" | "unreadable" |
    /// "failed"
    pub code: &'static str,
    /// `context/namespace` of the saved target.
    pub saved: String,
    /// Technical text in English; never the Secret's content.
    pub detail: String,
    /// Whether a backup was stopped by it.
    pub backup: bool,
}

impl From<SecretError> for String {
    fn from(error: SecretError) -> Self {
        let body = serde_json::to_string(&error).unwrap_or_default();
        format!("secret_unread:{body}")
    }
}

pub(crate) async fn read(
    context: String,
    namespace: String,
) -> Result<Vec<CredentialItem>, SecretError> {
    match resolve_cli_path("kubectl") {
        Ok(kubectl) => read_with(&kubectl, LIMIT, &context, &namespace).await,
        Err(e) => Err(error("failed", &context, &namespace, e)),
    }
}

fn error(code: &'static str, context: &str, namespace: &str, detail: String) -> SecretError {
    SecretError {
        code,
        saved: format!("{context}/{namespace}"),
        detail,
        backup: false,
    }
}

/// Kills the process group of a `kubectl` run that did not end by itself, so that a login
/// plugin it started does not outlive it; `kill_on_drop` only reaches `kubectl`.
struct Group(Option<u32>);

impl Group {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take().filter(|p| *p > 1 && *p <= i32::MAX as u32) {
            // SAFETY: plain syscall; `process_group(0)` made this child the group's leader.
            unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

pub(crate) async fn read_with(
    program: &Path,
    limit: Duration,
    context: &str,
    namespace: &str,
) -> Result<Vec<CredentialItem>, SecretError> {
    let fail = |code, detail| error(code, context, namespace, detail);
    let run_failed = |e: std::io::Error| fail("failed", format!("kubectl execution failed: {e}"));
    let mut child = external_command_at(program, None)
        .args(["--context", context, REQUEST_TIMEOUT])
        .args(["get", "secret", SECRET, "-n", namespace, "-o", "json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(run_failed)?;
    let mut group = Group(child.id());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    // The pipes stay open while a login plugin holds them, so the limit covers them too.
    let run = async { tokio::join!(child.wait(), read_all(stdout), read_all(stderr)) };
    let Ok((status, stdout, stderr)) = tokio::time::timeout(limit, run).await else {
        group.kill();
        let _ = child.wait().await;
        let detail = format!("kubectl did not finish within {} s", limit.as_secs());
        return Err(fail("timeout", detail));
    };
    // It ended by itself: what a plugin deliberately left running is not ours to end.
    group.0 = None;
    if !status.map_err(run_failed)?.success() {
        let stderr = String::from_utf8_lossy(&stderr.map_err(run_failed)?).into_owned();
        let (code, detail) = failure(&stderr);
        return Err(fail(code, detail));
    }
    credentials(&stdout.map_err(run_failed)?).map_err(|detail| fail("unreadable", detail))
}

/// What a failed `kubectl get` said, judged by its last line: earlier lines are retries and
/// whatever a login plugin printed. `not_found` needs the API server's answer about this very
/// Secret, because it is the one failure a backup continues after.
fn failure(stderr: &str) -> (&'static str, String) {
    let last = stderr.lines().rfind(|line| !line.trim().is_empty());
    let last = last.unwrap_or_default().trim();
    let no_connection = last.starts_with("Unable to connect to the server")
        || last.starts_with("The connection to the server");
    let timed_out = [
        "Client.Timeout exceeded",
        "context deadline exceeded",
        "i/o timeout",
        "TLS handshake timeout",
    ];
    let code = if last == format!("Error from server (NotFound): secrets \"{SECRET}\" not found") {
        "not_found"
    } else if last.starts_with("Error from server (Forbidden)") {
        "forbidden"
    } else if last.contains("You must be logged in to the server")
        || last.contains("getting credentials:")
    {
        "unauthorized"
    } else if no_connection && timed_out.iter().any(|sign| last.contains(sign)) {
        "timeout"
    } else if no_connection {
        "unreachable"
    } else {
        "failed"
    };
    (code, last.chars().take(300).collect())
}

/// Both keys, decoded. `kubectl -o json` gives `data` base64-encoded even when the manifest
/// wrote `stringData`.
fn credentials(stdout: &[u8]) -> Result<Vec<CredentialItem>, String> {
    let json: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|e| format!("Failed to parse secret response: {e}"))?;
    ["access-key-id", "secret-access-key"]
        .into_iter()
        .map(|key| {
            let value = json["data"][key]
                .as_str()
                .and_then(|encoded| BASE64.decode(encoded).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| format!("Secret has no readable {key}."))?;
            Ok(CredentialItem {
                key: key.into(),
                value,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
