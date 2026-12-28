//! #400 (D70): the one read of the SeaweedFS S3 credential Secret. It always ends, and says why
//! when it gives no credentials.
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::time::Duration;

use super::CredentialItem;
use crate::services::bounded::{redacted, Kubectl, RunError, READ_LIMIT};

const SECRET: &str = "seaweedfs-s3-credentials";

/// Lower than the read's limit, so that an unanswered request is reported by kubectl itself.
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
    match Kubectl::find() {
        Ok(kubectl) => read_with(&kubectl, READ_LIMIT, &context, &namespace).await,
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

pub(crate) async fn read_with(
    kubectl: &Kubectl,
    limit: Duration,
    context: &str,
    namespace: &str,
) -> Result<Vec<CredentialItem>, SecretError> {
    let fail = |code, detail| error(code, context, namespace, detail);
    let args = ["--context", context, REQUEST_TIMEOUT]
        .into_iter()
        .chain(["get", "secret", SECRET, "-n", namespace, "-o", "json"]);
    let output = match kubectl.run(args, None, limit).await {
        Ok(output) => output,
        Err(RunError::TimedOut { limit, .. }) => {
            let detail = format!("kubectl did not finish within {} s", limit.as_secs());
            return Err(fail("timeout", detail));
        }
        Err(RunError::Io(e)) => {
            return Err(fail("failed", format!("kubectl execution failed: {e}")))
        }
    };
    if !output.status.success() {
        let (code, detail) = failure(&String::from_utf8_lossy(&output.stderr));
        return Err(fail(code, detail));
    }
    credentials(&output.stdout).map_err(|detail| fail("unreadable", detail))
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
