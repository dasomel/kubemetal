//! #400 (D70): the one read of the SeaweedFS S3 credential Secret. It always ends, and says why
//! when it gives no credentials.
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::CredentialItem;
use crate::services::process::{external_command_at, process_group_is_empty, resolve_cli_path};
use crate::services::support_bundle::redact_text;

const SECRET: &str = "seaweedfs-s3-credentials";

/// How long the whole `kubectl` run may take, login plugin included. A screen waits for it, so
/// it is short; a token refresh (seconds) and a few round trips over a slow VPN fit well inside.
/// `--request-timeout` is lower, so an unanswered request is reported by kubectl itself, but it
/// does not bound a login plugin (measured with kubectl 1.38: still running at 40 s with 3 s).
const LIMIT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: &str = "--request-timeout=15s";
/// What a process group past `LIMIT` gets between SIGTERM and SIGKILL, so that a login plugin
/// saving a rotated token can finish.
const TERM_GRACE: Duration = Duration::from_secs(1);
/// How long the pipes are still read once `kubectl` has ended and something else holds them.
const PIPE_GRACE: Duration = Duration::from_secs(1);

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

/// The process group of a `kubectl` run that has not ended by itself, so that a login plugin it
/// started does not outlive it; `kill_on_drop` only reaches `kubectl`. It is signalled only
/// while `kubectl` is not reaped, which keeps the group id its own.
struct Group(Option<u32>);

impl Group {
    fn id(&self) -> Option<u32> {
        self.0.filter(|p| *p > 1 && *p <= i32::MAX as u32)
    }

    fn signal(&self, signal: i32) {
        if let Some(pid) = self.id() {
            // SAFETY: plain syscall; `process_group(0)` made this child the group's leader.
            unsafe { libc::killpg(pid as i32, signal) };
        }
    }

    /// SIGTERM, then SIGKILL for what is still there after `TERM_GRACE`.
    async fn end(&mut self) {
        let Some(pid) = self.id() else { return };
        self.signal(libc::SIGTERM);
        let until = tokio::time::Instant::now() + TERM_GRACE;
        while !process_group_is_empty(pid) && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !process_group_is_empty(pid) {
            self.signal(libc::SIGKILL);
        }
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // The read was abandoned: nothing waits, so nothing is given time.
        self.signal(libc::SIGKILL);
    }
}

async fn read_into(
    pipe: Option<impl AsyncRead + Unpin>,
    bytes: &mut Vec<u8>,
) -> std::io::Result<()> {
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(bytes).await?;
    }
    Ok(())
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
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let mut pipes = Box::pin(async {
        let (a, b) = tokio::join!(read_into(out, &mut stdout), read_into(err, &mut stderr));
        a.and(b)
    });
    let mut read = None;
    let waited = tokio::time::timeout(limit, async {
        loop {
            tokio::select! {
                status = child.wait() => break status,
                done = &mut pipes, if read.is_none() => read = Some(done),
            }
        }
    })
    .await;
    let Ok(status) = waited else {
        // The pipes stay open meanwhile: a plugin that writes as it stops is not cut off.
        group.end().await;
        let _ = child.wait().await;
        let detail = format!("kubectl did not finish within {} s", limit.as_secs());
        return Err(fail("timeout", detail));
    };
    // It ended by itself: what a plugin deliberately left running is not ours to end.
    group.0 = None;
    if read.is_none() {
        // Something else may hold the pipes for good; what `kubectl` wrote is there by now.
        read = tokio::time::timeout(PIPE_GRACE, &mut pipes).await.ok();
    }
    drop(pipes);
    read.unwrap_or(Ok(())).map_err(run_failed)?;
    if !status.map_err(run_failed)?.success() {
        let (code, detail) = failure(&String::from_utf8_lossy(&stderr));
        return Err(fail(code, detail));
    }
    credentials(&stdout).map_err(|detail| fail("unreadable", detail))
}

/// Hides what may be `user:password@`, from the first `://` or `name:value` without a space to
/// the last `@` of the line. A password may hold spaces, quotes, `@` or `://`, so no word or
/// authority boundary is trusted: more is hidden rather than less.
fn without_userinfo(line: &str) -> String {
    let Some(at) = line.rfind('@') else {
        return line.into();
    };
    let head = &line[..at];
    let glued = |colon: &usize| {
        let before = head[..*colon].chars().next_back();
        let after = head[colon + 1..].chars().next();
        before.is_some_and(|c| !c.is_whitespace()) && after.is_some_and(|c| !c.is_whitespace())
    };
    let colon = head.match_indices(':').map(|(i, _)| i).find(glued);
    let Some(first) = colon.into_iter().chain(head.find("://")).min() else {
        return line.into();
    };
    let start = if head[first..].starts_with("://") {
        first + 3
    } else {
        // Without a scheme the name before the colon goes too.
        // The matched space may be several bytes (U+00A0, U+3000).
        head[..first]
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace() || *c == '"')
            .map_or(0, |(i, c)| i + c.len_utf8())
    };
    format!("{}[REDACTED]{}", &line[..start], &line[at..])
}

/// The line as it may be shown. The userinfo goes first: the support bundle's redactor, which
/// covers tokens, keys and the home path, may remove the `@` and keep what precedes it.
fn redacted(line: &str) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    redact_text(&without_userinfo(line), home.as_deref())
}

/// What a failed `kubectl get` said. The code and detail come from the last line that states an
/// error, since help, HTML and retry lines surround it. `not_found` is the one failure a backup
/// continues after, so it needs the API server's answer about this very Secret as the last line.
fn failure(stderr: &str) -> (&'static str, String) {
    let lines = || {
        stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let not_found = format!("Error from server (NotFound): secrets \"{SECRET}\" not found");
    let last = lines().next_back().unwrap_or_default();
    let states_error = [
        "Unable to connect to the server",
        "The connection to the server",
        "Error from server",
        "error:",
    ];
    let said = lines()
        .rfind(|line| states_error.iter().any(|start| line.starts_with(start)))
        .unwrap_or(last);
    let no_connection = said.starts_with("Unable to connect to the server")
        || said.starts_with("The connection to the server");
    let cut_off =
        no_connection || said.starts_with("error: unexpected error when reading response body");
    let timed_out = [
        "Client.Timeout exceeded",
        "Client.Timeout or context cancellation",
        "context deadline exceeded",
        "i/o timeout",
        "TLS handshake timeout",
    ];
    let code = if last == not_found {
        "not_found"
    } else if said.starts_with("Error from server (Forbidden)") {
        "forbidden"
    } else if said.contains("You must be logged in to the server")
        || said.contains("getting credentials:")
    {
        "unauthorized"
    } else if cut_off && timed_out.iter().any(|sign| said.contains(sign)) {
        "timeout"
    } else if no_connection {
        "unreachable"
    } else {
        "failed"
    };
    (code, redacted(said).chars().take(300).collect())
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
