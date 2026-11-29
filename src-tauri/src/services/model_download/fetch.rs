//! D56: per-file transfer with explicit failure reasons, bounded retry and resume.
//!
//! The per-file transfer is injected (`fetch(url, dest)`) so the skip/resume/retry
//! policy is testable without a network; production passes [`curl_fetch`].
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::services::process::external_command;

/// Outer attempts per file. Each attempt is itself a curl run with `--retry 5`, and a
/// later attempt resumes from whatever the earlier one left on disk.
pub(crate) const FILE_ATTEMPTS: u32 = 4;
/// Base delay between outer attempts (multiplied by the attempt number).
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_STDERR_CHARS: usize = 2000;

pub(crate) struct RemoteFile {
    /// Validated relative path inside the payload directory.
    pub rel: PathBuf,
    pub url: String,
    /// Size from the HF tree entry (`lfs.size`, else `size`). `None` means unverifiable.
    pub expected_size: Option<u64>,
}

/// Formats a curl failure so the reason is never empty: the exit code (or the
/// absence of one) is always present, the HTTP status when curl reported a real one,
/// and curl's own error text — or an explicit note that it printed none.
pub(crate) fn describe_curl_failure(code: Option<i32>, http: &str, stderr: &[u8]) -> String {
    let mut head = match code {
        Some(code) => format!("curl exit {code}"),
        None => "curl ended without an exit code (killed by a signal)".to_string(),
    };
    let http = http.trim();
    if http.len() == 3 && http.bytes().all(|b| b.is_ascii_digit()) && http != "000" {
        head.push_str(&format!(", last HTTP status {http}"));
    }
    // `--retry` repeats the same error line per retry; keep one copy of each run.
    let raw = String::from_utf8_lossy(stderr);
    let mut lines: Vec<&str> = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    let joined = lines.join(" | ");
    let text = joined.as_str();
    let detail = if text.is_empty() {
        "curl printed no error text".to_string()
    } else if text.chars().count() > MAX_STDERR_CHARS {
        let cut: String = text.chars().take(MAX_STDERR_CHARS).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    };
    format!("{head}: {detail}")
}

/// Shared curl flags for every Hugging Face request: show errors (`-sS`), fail on
/// HTTP errors (`-f`), follow the CDN redirect (`-L`), bounded connect time and retry.
pub(crate) const CURL_BASE_ARGS: [&str; 10] = [
    "-sS",
    "-f",
    "-L",
    "--connect-timeout",
    "30",
    "--retry",
    "5",
    "--retry-delay",
    "2",
    "--retry-all-errors",
];

/// Downloads `url` into `dest`, resuming from an existing partial file (`-C -`).
/// A stalled transfer (<1 KiB/s for 60 s) fails instead of hanging forever.
pub(crate) async fn curl_fetch(url: String, dest: PathBuf) -> Result<(), String> {
    let output = external_command("curl")?
        .kill_on_drop(true)
        .args(CURL_BASE_ARGS)
        .args(["--speed-limit", "1024", "--speed-time", "60", "-C", "-"])
        .args(["-w", "%{http_code}", "-o"])
        .arg(&dest)
        .arg(&url)
        .output()
        .await
        .map_err(|e| format!("curl execution failed: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let mut reason = describe_curl_failure(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &output.stderr,
    );
    // CURLE_RANGE_ERROR: the server would not resume this partial file. Restart it
    // on the next attempt rather than retrying an impossible resume forever.
    if output.status.code() == Some(33) {
        match std::fs::remove_file(&dest) {
            Ok(()) => reason.push_str(" (partial file discarded; the next attempt restarts it)"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => reason.push_str(&format!(" (could not discard partial file: {e})")),
        }
    }
    Err(reason)
}

enum Local {
    Missing,
    Partial(u64),
    Complete,
    Oversized(u64),
    Unverifiable,
}

async fn inspect(dest: &Path, expected: Option<u64>) -> Result<Local, String> {
    let metadata = match tokio::fs::symlink_metadata(dest).await {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Local::Missing),
        Err(e) => return Err(format!("Cannot inspect {}: {e}", dest.display())),
    };
    if !metadata.is_file() {
        return Err(format!(
            "Refusing to download over a non-regular file: {}",
            dest.display()
        ));
    }
    let len = metadata.len();
    Ok(match expected {
        None => Local::Unverifiable,
        Some(expected) if len == expected => Local::Complete,
        Some(expected) if len > expected => Local::Oversized(len),
        Some(_) => Local::Partial(len),
    })
}

/// Fetches every file into `payload`, skipping files already complete by size and
/// resuming partial ones. Calls `on_file` once per file that is complete.
pub(crate) async fn fetch_all<F, Fut>(
    payload: &Path,
    files: &[RemoteFile],
    fetch: F,
    retry_delay: Duration,
    mut on_file: impl FnMut(),
) -> Result<(), String>
where
    F: Fn(String, PathBuf) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    for file in files {
        let dest = payload.join(&file.rel);
        if !dest.starts_with(payload) {
            return Err(format!("Path traversal detected: {}", file.rel.display()));
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create directory: {e}"))?;
        }
        let shown = file.rel.display();
        let mut fetches = 0u32;
        let mut fetched_ok = false;
        let mut last_error: Option<String> = None;
        loop {
            match inspect(&dest, file.expected_size).await? {
                Local::Complete => break,
                Local::Unverifiable if fetched_ok => break,
                Local::Unverifiable => remove(&dest).await?,
                Local::Oversized(len) => {
                    // Larger than the pinned tree says: not this revision's bytes.
                    remove(&dest).await?;
                    last_error = Some(format!(
                        "local file had {len} bytes, more than the expected {}; restarted",
                        file.expected_size.unwrap_or_default()
                    ));
                }
                Local::Partial(len) if fetched_ok => {
                    last_error = Some(format!(
                        "curl reported success but the file has {len} of {} bytes",
                        file.expected_size.unwrap_or_default()
                    ));
                }
                Local::Partial(_) | Local::Missing => {}
            }
            if fetches == FILE_ATTEMPTS {
                let reason = last_error
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or_else(|| "transfer failed without any error detail".into());
                return Err(format!(
                    "{shown} download failed after {fetches} attempts: {reason}"
                ));
            }
            if fetches > 0 {
                tokio::time::sleep(retry_delay * fetches).await;
            }
            fetches += 1;
            match fetch(file.url.clone(), dest.clone()).await {
                Ok(()) => fetched_ok = true,
                Err(e) => {
                    fetched_ok = false;
                    last_error = Some(e);
                }
            }
        }
        on_file();
    }
    Ok(())
}

async fn remove(dest: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(dest).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot discard {}: {e}", dest.display())),
    }
}
