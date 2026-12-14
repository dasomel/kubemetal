//! D61 (#221): user-initiated removal of ONE model-download staging attempt.
//!
//! The inventory (D53) stays read-only; this is the only path that deletes staging.
//! Every guard below either proves the attempt is not in use by a KubeMetal process or
//! refuses with a reason. What no guard can prove — an older KubeMetal build that took
//! no lock, or a curl child still exiting after its app died — is left to the user's
//! confirmation; the UI says so for attempts without an `interrupted` marker.
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use super::inventory::{entry_id, measure_attempt};
use super::{
    real_dir, rename_exclusive, staging_root, DirLock, ACTIVE_ATTEMPTS, MARKER_FILE, NEXT_ATTEMPT,
    REMOVING_PREFIX,
};

const MAX_ID_BYTES: usize = 255;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[cfg_attr(test, derive(specta::Type))]
pub struct RemovedStagingAttempt {
    pub id: String,
    /// Size measured under the locks just before removal; `null` when the bounded walk
    /// was incomplete. An observation, not "bytes freed": a still-open file keeps its
    /// space until its last holder closes it.
    pub observed_bytes: Option<u64>,
}

/// Decodes an inventory id back to its single directory-entry name. Only the exact
/// encoding `entry_id` produces is accepted, so one name has exactly one id.
fn decode_id(id: &str) -> Result<OsString, String> {
    let invalid = || "invalid_id: not a staging attempt id".to_string();
    if id.is_empty()
        || id.len() > MAX_ID_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._%-".contains(&b))
    {
        return Err(invalid());
    }
    let raw = id.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = raw
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .ok_or_else(invalid)?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| invalid())?);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(invalid());
    }
    let name = OsString::from_vec(bytes);
    if entry_id(&name) != id {
        return Err(invalid());
    }
    Ok(name)
}

/// Every refusal starts with a reason code. A symlink or non-directory swapped in
/// after the `lstat` (O_NOFOLLOW → ELOOP, O_DIRECTORY → ENOTDIR) is `not_a_directory`;
/// any other OS failure is `io_error`.
fn open_error(what: &str, e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
            format!("not_a_directory: {what} is not a real directory ({e})")
        }
        _ => format!("io_error: cannot lock {what}: {e}"),
    }
}

fn tombstone_path(root: &Path) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("io_error: cannot timestamp staging removal: {e}"))?
        .as_nanos();
    Ok(root.join(format!(
        "{REMOVING_PREFIX}{}-{stamp}-{}",
        std::process::id(),
        NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
    )))
}

/// Unlinks `attempt.json` relative to the locked attempt descriptor (never a path, so
/// a swapped name cannot redirect it; `unlinkat` never follows the final component).
fn unlink_marker(lock: &DirLock) -> io::Result<()> {
    let name = CString::new(MARKER_FILE)?;
    // SAFETY: the descriptor is owned by `lock` and open; name is NUL terminated.
    if unsafe { libc::unlinkat(lock.0.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        return Ok(()); // legacy attempt or an earlier removal already did it
    }
    Err(error)
}

fn remove(models: &Path, id: &str) -> Result<RemovedStagingAttempt, String> {
    remove_with(models, id, |path| fs::remove_dir_all(path))
}

fn remove_with(
    models: &Path,
    id: &str,
    remove_tree: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<RemovedStagingAttempt, String> {
    let name = decode_id(id)?;
    let root = staging_root(models);
    let root_metadata = match fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err("not_found: the download staging root does not exist".into())
        }
        Err(e) => {
            return Err(format!(
                "io_error: cannot inspect download staging root: {e}"
            ))
        }
    };
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err("not_a_directory: the download staging root is not a real directory".into());
    }
    // Same lock as create/adopt: no attempt is mid-creation or mid-adoption while we look.
    let root_lock = match DirLock::acquire(&root, true) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Err("io_error: download staging root lock unavailable".into()),
        Err(e) => return Err(open_error("the download staging root", &e)),
    };
    if root_lock.identity().ok() != Some((root_metadata.dev(), root_metadata.ino())) {
        return Err("identity_changed: the download staging root was replaced".into());
    }
    let candidate = root.join(&name);
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(format!("not_found: staging attempt {id} no longer exists"))
        }
        Err(e) => {
            return Err(format!(
                "io_error: cannot inspect staging attempt {id}: {e}"
            ))
        }
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!(
            "not_a_directory: staging entry {id} is not a real directory; left untouched"
        ));
    }
    let observed = (metadata.dev(), metadata.ino());
    // D53: path *and* identity — a bare path or inode can be stale.
    if ACTIVE_ATTEMPTS
        .lock()
        .map_err(|e| format!("io_error: {e}"))?
        .get(&candidate)
        == Some(&observed)
    {
        return Err(format!(
            "active: staging attempt {id} is a download running in this app"
        ));
    }
    let lock = match DirLock::acquire(&candidate, false) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Err(format!(
                "in_use: staging attempt {id} is locked by another KubeMetal download"
            ))
        }
        Err(e) => return Err(open_error(&format!("staging attempt {id}"), &e)),
    };
    if lock.identity().ok() != Some(observed) {
        return Err(format!(
            "identity_changed: staging attempt {id} was replaced while locking"
        ));
    }
    let observed_bytes = lock.0.try_clone().ok().and_then(measure_attempt);
    let tombstone = if name.as_bytes().starts_with(REMOVING_PREFIX.as_bytes()) {
        // Retry of a removal that stopped part-way: it is already out of adoption's reach.
        candidate
    } else {
        let tombstone = tombstone_path(&root)?;
        rename_exclusive(&candidate, &tombstone)
            .map_err(|e| format!("io_error: cannot move staging attempt {id} aside: {e}"))?;
        // The lock follows the directory, so its identity proves what moved.
        if real_dir(&tombstone).map(|m| (m.dev(), m.ino())) != Some(observed) {
            let _ = rename_exclusive(&tombstone, &candidate);
            return Err(format!(
                "identity_changed: staging attempt {id} was replaced while moving it aside"
            ));
        }
        tombstone
    };
    let tombstone_id = tombstone
        .file_name()
        .map(entry_id)
        .unwrap_or_else(|| id.to_string());
    // Marker first: a half-removed attempt must never look resumable (D56).
    unlink_marker(&lock).map_err(|e| {
        format!(
            "partially_removed: {tombstone_id}; attempt marker could not be removed ({e}); \
             this build will not resume it"
        )
    })?;
    remove_tree(&tombstone).map_err(|e| {
        format!("partially_removed: {tombstone_id}; marker removed, will not resume: {e}")
    })?;
    // D22: success only once the entry is observably gone.
    match fs::symlink_metadata(&tombstone) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(format!(
                "partially_removed: {tombstone_id}; marker removed, will not resume: \
                 the directory is still present"
            ))
        }
        Err(e) => {
            return Err(format!(
                "partially_removed: {tombstone_id}; cannot confirm removal: {e}"
            ))
        }
    }
    drop(lock);
    drop(root_lock);
    Ok(RemovedStagingAttempt {
        id: id.to_string(),
        observed_bytes,
    })
}

pub(crate) async fn remove_attempt(
    models: PathBuf,
    id: String,
) -> Result<RemovedStagingAttempt, String> {
    tokio::task::spawn_blocking(move || remove(&models, &id))
        .await
        .map_err(|e| format!("io_error: staging removal worker failed: {e}"))?
}

#[cfg(test)]
mod tests;
