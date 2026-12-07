//! D53: read-only, bounded snapshots; absence of a registered attempt proves no liveness.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

mod directory;
use directory::{open_in, open_inventory_root, Directory};

const MAX_ENTRIES: usize = 4096;
const MAX_ATTEMPTS: usize = 128;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Serialize)]
pub struct StagingEntry {
    pub id: String,
    pub size_bytes: Option<u64>,
    pub state: &'static str,
    pub reason: &'static str,
    /// D56: what the attempt's own marker records, if it has a readable one. This is
    /// the app's record of which repo/commit the payload belongs to and whether its
    /// transfer stopped — not liveness or deletion-safety evidence.
    pub marker: Option<StagingMarker>,
    pub errors: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct StagingMarker {
    pub repo_id: String,
    pub revision: String,
    /// `interrupted` (next same-commit download adopts it) or `in_progress`
    /// (never adopted automatically).
    pub state: String,
}

#[derive(Debug, Serialize)]
pub struct StagingInventory {
    pub state: &'static str,
    pub observed_at_unix_ms: u64,
    pub entries: Vec<StagingEntry>,
    pub errors: Vec<String>,
    pub truncated: bool,
}

/// Bounded size of one opened attempt directory; `None` when the walk was incomplete
/// (an error or a cap), never a partial total presented as complete (D22).
pub(super) fn measure_attempt(file: File) -> Option<u64> {
    let mut remaining = MAX_ENTRIES;
    let mut truncated = false;
    measure(file, &mut remaining, 0, &mut truncated)
        .ok()
        .filter(|_| !truncated)
}

fn measure(
    file: File,
    remaining: &mut usize,
    depth: usize,
    truncated: &mut bool,
) -> Result<u64, String> {
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Err("Unsupported staging entry type".into());
    }
    if depth >= MAX_DEPTH {
        *truncated = true;
        return Err("Staging depth limit reached".into());
    }
    let dir = Directory::new(file).map_err(|e| e.to_string())?;
    let mut total = 0u64;
    while let Some(name) = dir.next().map_err(|e| {
        *truncated = true;
        e.to_string()
    })? {
        if *remaining == 0 {
            *truncated = true;
            return Err("Staging entry limit reached".into());
        }
        *remaining -= 1;
        let child = dir
            .open(&name)
            .map_err(|e| format!("{}: {e}", name.to_string_lossy()))?;
        total = total
            .checked_add(measure(child, remaining, depth + 1, truncated)?)
            .ok_or("Staging size overflow")?;
    }
    Ok(total)
}

pub(super) fn entry_id(name: &OsStr) -> String {
    name.as_bytes()
        .iter()
        .map(|&byte| {
            if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Reads `attempt.json` relative to the already-open attempt descriptor. A missing
/// marker (pre-D56 attempt or a crash before it was written) is `None`, not an error.
fn read_marker(attempt: &File) -> Result<Option<StagingMarker>, String> {
    let file = match open_in(attempt, OsStr::new(super::MARKER_FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", super::MARKER_FILE)),
    };
    let metadata = file
        .metadata()
        .map_err(|e| format!("{}: {e}", super::MARKER_FILE))?;
    if !metadata.is_file() {
        return Err(format!("{}: not a regular file", super::MARKER_FILE));
    }
    let mut bytes = Vec::new();
    file.take(super::MAX_MARKER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", super::MARKER_FILE))?;
    let marker = super::parse_marker(&bytes)?;
    Ok(Some(StagingMarker {
        repo_id: marker.repo_id,
        revision: marker.revision,
        state: marker.state,
    }))
}

pub(super) fn scan(
    models: &Path,
    active: &HashMap<std::path::PathBuf, (u64, u64)>,
) -> Result<StagingInventory, String> {
    scan_with(models, active, || {}, |dir| dir.next())
}

fn scan_with(
    models: &Path,
    active: &HashMap<std::path::PathBuf, (u64, u64)>,
    before_open: impl FnOnce(),
    mut next: impl FnMut(&Directory) -> io::Result<Option<OsString>>,
) -> Result<StagingInventory, String> {
    let mut report = StagingInventory {
        state: "unknown",
        observed_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis()
            .try_into()
            .map_err(|_| "Timestamp overflow")?,
        entries: vec![],
        errors: vec![],
        truncated: false,
    };
    let root = super::staging_root(models);
    let file = match open_inventory_root(&root, before_open) {
        Ok(Some(file)) => file,
        Ok(None) => {
            report.state = "not_created";
            return Ok(report);
        }
        Err(e) => {
            report.errors.push(format!("Cannot read staging root: {e}"));
            return Ok(report);
        }
    };
    let dir = match Directory::new(file) {
        Ok(dir) => dir,
        Err(e) => {
            report.truncated = true;
            report
                .errors
                .push(format!("Cannot enumerate staging root: {e}"));
            return Ok(report);
        }
    };
    report.state = "observed";
    let mut remaining = MAX_ENTRIES;
    loop {
        let name = match next(&dir) {
            Ok(Some(name)) => name,
            Ok(None) => break,
            Err(e) => {
                report.truncated = true;
                report
                    .errors
                    .push(format!("Cannot enumerate staging entry: {e}"));
                break;
            }
        };
        if remaining == 0 || report.entries.len() == MAX_ATTEMPTS {
            report.truncated = true;
            report.errors.push("Staging scan limit reached".into());
            break;
        }
        remaining -= 1;
        let opened = dir
            .open(&name)
            .and_then(|file| Ok((file.metadata()?, file)));
        let registered = opened.as_ref().is_ok_and(|(metadata, _)| {
            metadata.is_dir()
                && active.get(&root.join(&name)) == Some(&(metadata.dev(), metadata.ino()))
        });
        // D61: a removal still running (this scan takes no root lock) or one that
        // stopped after its rename. Never registered or adopted.
        let removing = name
            .as_bytes()
            .starts_with(super::REMOVING_PREFIX.as_bytes());
        let mut entry = StagingEntry {
            id: entry_id(&name),
            size_bytes: None,
            state: if registered && !removing {
                "active"
            } else {
                "unknown"
            },
            reason: if removing {
                "removal_incomplete"
            } else if registered {
                "registered_attempt"
            } else {
                "no_durable_liveness_evidence"
            },
            marker: None,
            errors: vec![],
        };
        if let Ok((metadata, file)) = &opened {
            if metadata.is_dir() {
                match read_marker(file) {
                    Ok(marker) => entry.marker = marker,
                    Err(e) => entry.errors.push(e),
                }
            }
        }
        match opened
            .map(|(_, file)| file)
            .map_err(|e| e.to_string())
            .and_then(|file| measure(file, &mut remaining, 0, &mut report.truncated))
        {
            Ok(size) => entry.size_bytes = Some(size),
            Err(e) => {
                entry.errors.push(e);
            }
        }
        report.entries.push(entry);
    }
    report.entries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(report)
}

pub(crate) async fn list(models: std::path::PathBuf) -> Result<StagingInventory, String> {
    tokio::task::spawn_blocking(move || {
        let active = super::ACTIVE_ATTEMPTS
            .lock()
            .map_err(|e| e.to_string())?
            .clone();
        scan(&models, &active)
    })
    .await
    .map_err(|e| format!("Staging inventory worker failed: {e}"))?
}

#[cfg(test)]
mod tests;
