//! D56: per-file transfer with explicit failure reasons, bounded retry and resume.
//!
//! The per-file transfer is injected (`fetch(url, dest)`) so the skip/resume/retry
//! policy is testable without a network; production passes [`curl_fetch`].
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::services::process::external_command;

/// Consecutive outer attempts that add no bytes before a file fails. An attempt that
/// makes progress resets this, so a flaky multi-GB transfer keeps resuming.
pub(crate) const MAX_STALLED_ATTEMPTS: u32 = 8;
/// Hard cap on outer attempts per file, progress or not.
pub(crate) const MAX_ATTEMPTS: u32 = 64;
/// Base delay between outer attempts; doubles per stalled attempt up to the cap.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(2);
const RETRY_DELAY_CAP: Duration = Duration::from_secs(60);
/// Upper bound on a server's `Retry-After` we are willing to wait.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(300);
const MAX_STDERR_CHARS: usize = 2000;

pub(crate) struct RemoteFile {
    /// Validated relative path inside the payload directory.
    pub rel: PathBuf,
    pub url: String,
    /// Size from the HF tree entry (`lfs.size`, else `size`). `None` means unverifiable.
    pub expected_size: Option<u64>,
    /// LFS `oid` (sha256 of the content), when the tree gives a 64-hex one.
    pub sha256: Option<String>,
}

/// One failed transfer attempt; `retry_after` is the server's hint, if any.
#[derive(Debug)]
pub(crate) struct FetchError {
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self {
            message,
            retry_after: None,
        }
    }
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

/// Flags for every Hugging Face request: show errors (`-sS`), fail on HTTP errors
/// (`-f`), follow the CDN redirect (`-L`), bounded connect time.
pub(crate) const CURL_BASE_ARGS: [&str; 5] = ["-sS", "-f", "-L", "--connect-timeout", "30"];
/// Small metadata GETs may retry inside curl: no fixed `--retry-delay`, so curl's
/// exponential backoff and the server's `Retry-After` apply.
pub(crate) const CURL_METADATA_RETRY: [&str; 3] = ["--retry", "3", "--retry-all-errors"];

/// `-w` output of a body transfer: HTTP status, then the `Retry-After` header.
pub(crate) fn parse_write_out(stdout: &[u8]) -> (String, Option<Duration>) {
    let text = String::from_utf8_lossy(stdout);
    let mut lines = text.lines();
    let http = lines.next().unwrap_or_default().trim().to_string();
    let retry_after = lines
        .next()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    (http, retry_after)
}

/// Downloads `url` into `dest`, resuming from an existing partial file (`-C -`).
/// No curl-internal retry: curl truncates its output back to the run's start before
/// each internal retry, which would throw away bytes; the outer loop in
/// [`fetch_all`] retries instead and every attempt resumes from disk. A stalled
/// transfer (<1 KiB/s for 60 s) fails instead of hanging forever.
pub(crate) async fn curl_fetch(url: String, dest: PathBuf) -> Result<(), FetchError> {
    let output = external_command("curl")?
        .kill_on_drop(true)
        .args(CURL_BASE_ARGS)
        .args([
            "--retry",
            "0",
            "--speed-limit",
            "1024",
            "--speed-time",
            "60",
        ])
        .args(["-C", "-", "-w", "%{http_code}\n%header{retry-after}", "-o"])
        .arg(&dest)
        .arg(&url)
        .output()
        .await
        .map_err(|e| format!("curl execution failed: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let (http, retry_after) = parse_write_out(&output.stdout);
    let mut message = describe_curl_failure(output.status.code(), &http, &output.stderr);
    // CURLE_RANGE_ERROR: the server would not resume this partial file. Restart it
    // on the next attempt rather than retrying an impossible resume forever.
    if output.status.code() == Some(33) {
        match std::fs::remove_file(&dest) {
            Ok(()) => message.push_str(" (partial file discarded; the next attempt restarts it)"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => message.push_str(&format!(" (could not discard partial file: {e})")),
        }
    }
    Err(FetchError {
        message,
        retry_after,
    })
}

enum Local {
    Missing,
    Partial(u64),
    Complete(u64),
    Oversized(u64),
    Unverifiable(u64),
}

impl Local {
    fn len(&self) -> u64 {
        match self {
            Local::Missing => 0,
            Local::Partial(n)
            | Local::Complete(n)
            | Local::Oversized(n)
            | Local::Unverifiable(n) => *n,
        }
    }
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
        None => Local::Unverifiable(len),
        Some(expected) if len == expected => Local::Complete(len),
        Some(expected) if len > expected => Local::Oversized(len),
        Some(_) => Local::Partial(len),
    })
}

/// Lowercase hex sha256 of a file (blocking; run it in `spawn_blocking`).
pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| format!("Cannot hash {}: {e}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Capped exponential backoff by consecutive stalled attempts, at least `Retry-After`.
pub(crate) fn delay(base: Duration, stalled: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = base
        .saturating_mul(1u32 << stalled.saturating_sub(1).min(16))
        .min(RETRY_DELAY_CAP);
    retry_after
        .map(|hint| hint.min(RETRY_AFTER_CAP))
        .map_or(backoff, |hint| hint.max(backoff))
}

/// Fetches every file into `payload`, skipping files already complete by size and
/// resuming partial ones. Calls `on_file` once per file that is complete.
///
/// D56: a resumed file — any fetch that started from bytes already on disk — must
/// match its LFS sha256 before it counts as complete; a mismatch discards it and
/// restarts. Resuming needs that hash, so a partial non-LFS file (small, no sha256 in
/// the tree) restarts from zero instead. Files never resumed are checked by size only.
pub(crate) async fn fetch_all<F, Fut>(
    payload: &Path,
    files: &[RemoteFile],
    fetch: F,
    retry_delay: Duration,
    mut on_file: impl FnMut(),
) -> Result<(), String>
where
    F: Fn(String, PathBuf) -> Fut,
    Fut: Future<Output = Result<(), FetchError>>,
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
        let mut attempts = 0u32;
        let mut stalled = 0u32;
        let mut fetched_ok = false;
        let mut resumed = false;
        let mut retry_after = None;
        // Progress = the file grew past its largest size so far; restarting a file
        // and re-downloading the same bytes is not progress.
        let mut high_water = 0u64;
        let mut last_error: Option<String> = None;
        loop {
            let local = inspect(&dest, file.expected_size).await?;
            match local {
                Local::Complete(_) if resumed && file.sha256.is_some() => {
                    let path = dest.clone();
                    let actual = tokio::task::spawn_blocking(move || sha256_file(&path))
                        .await
                        .map_err(|e| format!("Hash task failed: {e}"))??;
                    if Some(&actual) == file.sha256.as_ref() {
                        break;
                    }
                    remove(&dest).await?;
                    resumed = false;
                    high_water = 0;
                    stalled += 1;
                    last_error = Some(format!(
                        "resumed file failed its sha256 check (got {actual}); restarted from zero"
                    ));
                }
                Local::Complete(_) => break,
                Local::Unverifiable(_) if fetched_ok => break,
                Local::Unverifiable(_) => remove(&dest).await?,
                Local::Oversized(len) => {
                    // Larger than the pinned tree says: not this revision's bytes.
                    remove(&dest).await?;
                    high_water = 0;
                    last_error = Some(format!(
                        "local file had {len} bytes, more than the expected {}; restarted",
                        file.expected_size.unwrap_or_default()
                    ));
                }
                Local::Partial(_) if file.sha256.is_none() => {
                    // No hash to verify a resume against: restart this (non-LFS) file.
                    remove(&dest).await?;
                    if fetched_ok {
                        last_error = Some(format!(
                            "curl reported success but the file is short of {} bytes",
                            file.expected_size.unwrap_or_default()
                        ));
                    }
                }
                Local::Partial(len) if fetched_ok => {
                    last_error = Some(format!(
                        "curl reported success but the file has {len} of {} bytes",
                        file.expected_size.unwrap_or_default()
                    ));
                }
                Local::Partial(_) | Local::Missing => {}
            }
            if stalled >= MAX_STALLED_ATTEMPTS || attempts >= MAX_ATTEMPTS {
                let reason = last_error
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or_else(|| "transfer failed without any error detail".into());
                return Err(format!(
                    "{shown} download failed after {attempts} attempts \
                     ({stalled} in a row without progress): {reason}"
                ));
            }
            if attempts > 0 {
                tokio::time::sleep(delay(retry_delay, stalled, retry_after.take())).await;
            }
            let before = inspect(&dest, file.expected_size).await?.len();
            resumed |= before > 0;
            attempts += 1;
            match fetch(file.url.clone(), dest.clone()).await {
                Ok(()) => fetched_ok = true,
                Err(e) => {
                    fetched_ok = false;
                    last_error = Some(e.message);
                    retry_after = e.retry_after;
                }
            }
            let after = inspect(&dest, file.expected_size).await?.len();
            if after > before.max(high_water) {
                high_water = after;
                stalled = 0;
            } else {
                stalled += 1;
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
/// disk and will be kept — a complete file, or an LFS partial that will be resumed.
/// Oversized files and non-LFS partials restart, so they count as nothing present.
pub(crate) fn remaining_bytes(payload: &Path, files: &[RemoteFile]) -> u64 {
    files
        .iter()
        .filter_map(|file| {
            let expected = file.expected_size?;
            let present = std::fs::symlink_metadata(payload.join(&file.rel))
                .ok()
                .filter(|m| {
                    m.is_file()
                        && (m.len() == expected || (m.len() < expected && file.sha256.is_some()))
                })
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
    // D57 fail-closed: without every size there is no honest requirement to check.
    let unsized_files = files.iter().filter(|f| f.expected_size.is_none()).count();
    if unsized_files > 0 {
        return Err(format!(
            "Hugging Face listed no size for {unsized_files} of {} files; cannot check free \
             disk space, so the download was not started",
            files.len()
        ));
    }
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
