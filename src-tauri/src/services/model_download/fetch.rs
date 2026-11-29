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

/// D57: bytes the pinned tree says the download needs, or `None` when any file has
/// no listed size (then no total is claimed).
pub(crate) fn total_bytes(files: &[RemoteFile]) -> Option<u64> {
    files
        .iter()
        .try_fold(0u64, |sum, file| sum.checked_add(file.expected_size?))
}

/// D57: refuse below `remaining + max(5% of remaining, 2 GiB)` free.
pub(crate) const MIN_MARGIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub(crate) fn margin_for(remaining: u64) -> u64 {
    (remaining / 20).max(MIN_MARGIN_BYTES)
}

/// Bytes still to transfer: each sized file's expected size minus what is already on
/// disk and will be resumed or skipped (a regular file no larger than expected). An
/// oversized or unsized existing file restarts, so it counts as nothing present.
pub(crate) fn remaining_bytes(payload: &Path, files: &[RemoteFile]) -> u64 {
    files
        .iter()
        .filter_map(|file| {
            let expected = file.expected_size?;
            let present = std::fs::symlink_metadata(payload.join(&file.rel))
                .ok()
                .filter(|m| m.is_file() && m.len() <= expected)
                .map_or(0, |m| m.len());
            Some(expected - present)
        })
        .fold(0u64, u64::saturating_add)
}

/// Free bytes available to this user on the volume holding `path` (`statvfs`).
pub(crate) fn free_bytes(path: &Path) -> Result<u64, String> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| format!("Cannot check free disk space: {e}"))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: c_path is NUL-terminated and stat points to writable storage.
    if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(format!(
            "Cannot check free disk space at {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: statvfs returned 0, so stat is initialized.
    let stat = unsafe { stat.assume_init() };
    // statvfs field widths differ per platform (macOS: u32 blocks, u64 fragment size).
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Decimal GB, matching Hugging Face and the UI's `formatSize`.
fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// Blocking disk precheck for `payload` (run it in `spawn_blocking`).
pub(crate) fn check_disk_space(
    payload: &Path,
    files: &[RemoteFile],
    free: impl FnOnce(&Path) -> Result<u64, String>,
) -> Result<(), String> {
    let remaining = remaining_bytes(payload, files);
    let margin = margin_for(remaining);
    let available = free(payload)?;
    let required = remaining.saturating_add(margin);
    if available < required {
        return Err(format!(
            "Not enough disk space: this download needs {} more ({remaining} bytes) plus a \
             {} safety margin = {} ({required} bytes), but only {} ({available} bytes) is \
             free on the volume holding {}",
            gb(remaining),
            gb(margin),
            gb(required),
            gb(available),
            payload.display()
        ));
    }
    Ok(())
}
