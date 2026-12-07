//! Per-attempt downloads stay outside the catalog until exclusive, same-volume promotion.
//!
//! Attempt layout (D56): `model-downloads/<pid>-<stamp>-<n>/{attempt.json, payload/}`.
//! Only `payload/` is promoted; `attempt.json` records which repo/commit the payload
//! belongs to and whether its transfer has stopped (`interrupted`) so a later download
//! of the same repo at the same commit can adopt it instead of starting from zero.
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub(crate) mod fetch;
pub(crate) mod inventory;
pub(crate) mod removal;

static ACTIVE_ATTEMPTS: LazyLock<Mutex<HashMap<PathBuf, (u64, u64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) const MARKER_FILE: &str = "attempt.json";
pub(crate) const PAYLOAD_DIR: &str = "payload";
const MARKER_SCHEMA: u32 = 1;
pub(crate) const MAX_MARKER_BYTES: u64 = 4096;
/// Transfer still running (or the app stopped before it could say otherwise). Never adopted.
pub(crate) const STATE_IN_PROGRESS: &str = "in_progress";
/// Written only after the transfer future returned an error, i.e. every curl child was awaited.
pub(crate) const STATE_INTERRUPTED: &str = "interrupted";
/// #221 (D61): an attempt being removed is first renamed to this prefix. Never adopted;
/// a leftover one is reported as `removal_incomplete` and can be removed again.
pub(crate) const REMOVING_PREFIX: &str = "removing-";

fn staging_root(models: &Path) -> PathBuf {
    models.with_file_name("model-downloads")
}

/// The exact source a payload was fetched from. `revision` is a pinned commit sha.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AttemptIdentity {
    pub repo_id: String,
    pub revision: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AttemptMarker {
    pub schema: u32,
    pub repo_id: String,
    pub revision: String,
    pub state: String,
}

/// A 40-hex-digit lowercase git commit id — the only revision form an attempt records.
pub(crate) fn is_commit_sha(revision: &str) -> bool {
    revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parses marker bytes, rejecting anything that is not a schema-1 record with a
/// pinned commit and a known state. Callers read at most `MAX_MARKER_BYTES`.
pub(crate) fn parse_marker(bytes: &[u8]) -> Result<AttemptMarker, String> {
    let marker: AttemptMarker =
        serde_json::from_slice(bytes).map_err(|e| format!("Unreadable attempt marker: {e}"))?;
    if marker.schema != MARKER_SCHEMA
        || !is_commit_sha(&marker.revision)
        || marker.repo_id.is_empty()
        || marker.repo_id.len() > 256
        || ![STATE_IN_PROGRESS, STATE_INTERRUPTED].contains(&marker.state.as_str())
    {
        return Err("Unrecognized attempt marker".into());
    }
    Ok(marker)
}

fn read_marker(attempt: &Path) -> Result<AttemptMarker, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(attempt.join(MARKER_FILE))
        .map_err(|e| format!("Cannot open attempt marker: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_MARKER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read attempt marker: {e}"))?;
    parse_marker(&bytes)
}

/// Replaces the marker atomically (temp file + rename inside the attempt directory).
fn write_marker(attempt: &Path, identity: &AttemptIdentity, state: &str) -> io::Result<()> {
    let marker = AttemptMarker {
        schema: MARKER_SCHEMA,
        repo_id: identity.repo_id.clone(),
        revision: identity.revision.clone(),
        state: state.into(),
    };
    let bytes = serde_json::to_vec(&marker).map_err(io::Error::other)?;
    let tmp = attempt.join(format!("{MARKER_FILE}.tmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, attempt.join(MARKER_FILE))
}

struct Registration(PathBuf);
impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE_ATTEMPTS.lock() {
            active.remove(&self.0);
        }
    }
}

fn register(staging: &Path) -> Result<(Registration, (u64, u64)), String> {
    // D53: registration lives only as long as this attempt, including abort.
    // Cost: process-local evidence only; restart returns unknown, never orphan.
    let metadata = fs::symlink_metadata(staging)
        .map_err(|e| format!("Cannot identify staging attempt: {e}"))?;
    let identity = (metadata.dev(), metadata.ino());
    ACTIVE_ATTEMPTS
        .lock()
        .map_err(|e| e.to_string())?
        .insert(staging.to_path_buf(), identity);
    Ok((Registration(staging.to_path_buf()), identity))
}

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(0);

fn fresh_attempt_path(staging_root: &Path) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("Cannot timestamp download attempt: {e}"))?
        .as_nanos();
    Ok(staging_root.join(format!(
        "{}-{stamp}-{}",
        std::process::id(),
        NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
    )))
}

fn real_dir(path: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// Exclusive, blocking `flock` on the staging root. Every change to the set of attempts
/// (create, adopt, remove) happens under it, so whoever holds it sees each attempt
/// either absent or already registered and locked by its owner (D56, D61).
fn lock_staging_root(staging_root: &Path) -> Result<DirLock, String> {
    match DirLock::acquire(staging_root, true) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err("Cannot lock download staging root: lock unavailable".into()),
        Err(e) => Err(format!("Cannot lock download staging root: {e}")),
    }
}

/// Advisory `flock` on a directory, released when dropped (the descriptor is
/// close-on-exec, so curl children never inherit it). Locks belong to the open file
/// description, so they exclude other processes *and* other opens in this process.
///
/// Drop unlocks explicitly (`LOCK_UN`) before closing. Closing alone releases the lock
/// only when the *last* reference to the open file description goes away, and a child
/// that any thread of this process is spawning at that instant holds a copy of every
/// descriptor until its exec closes the close-on-exec ones. Measured on macOS: with
/// 4 threads spawning `/usr/bin/true` through std's default `posix_spawn`, 221 of
/// 40,000 close-only releases were still held at the next non-blocking `flock`
/// (fork path: 1,727); with `LOCK_UN` first, 0 of 40,000 on both paths. An adopter
/// treats a held candidate as "in use elsewhere" and skips it, so the stale hold
/// silently turned a resume into a fresh download (CI run 46420775476).
pub(crate) struct DirLock(fs::File);

impl Drop for DirLock {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned by self.0 and still open here.
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN) };
    }
}

impl DirLock {
    /// `blocking=false` returns `Ok(None)` when another holder has it.
    pub(crate) fn acquire(path: &Path, blocking: bool) -> io::Result<Option<Self>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let op = libc::LOCK_EX | if blocking { 0 } else { libc::LOCK_NB };
        // SAFETY: file owns a live descriptor for the duration of the call.
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), op) } == 0 {
            return Ok(Some(Self(file)));
        }
        let error = io::Error::last_os_error();
        if !blocking && error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        Err(error)
    }

    /// Device/inode of the locked directory itself, independent of its current name.
    fn identity(&self) -> io::Result<(u64, u64)> {
        let metadata = self.0.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
}

/// Why a download failed, and whether its partial payload was kept for the next run.
#[derive(Debug)]
pub(crate) struct DownloadFailure {
    pub message: String,
    /// True only when the attempt was kept *and* its marker now says `interrupted`,
    /// so a later download at the same commit will adopt it.
    pub resumable: bool,
}

impl DownloadFailure {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            resumable: false,
        }
    }
}

struct Attempt {
    staging: PathBuf,
    payload: PathBuf,
    destination: PathBuf,
    identity: AttemptIdentity,
    _registration: Registration,
    /// D56: held for the attempt's whole life so no other process can adopt it.
    _lock: DirLock,
}

impl Attempt {
    /// Refuses an existing destination and ensures the app-owned staging root.
    fn check_roots(models: &Path, name: &str) -> Result<(PathBuf, PathBuf), String> {
        let destination = models.join(name);
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(format!(
                    "Model destination already exists: {}",
                    destination.display()
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot inspect model destination: {e}")),
        }
        fs::create_dir_all(models).map_err(|e| format!("Cannot create models root: {e}"))?;
        let staging_root = staging_root(models);
        match fs::DirBuilder::new().mode(0o700).create(&staging_root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&staging_root)
                    .map_err(|e| format!("Cannot inspect staging root: {e}"))?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err("Download staging root must be a real directory".into());
                }
            }
            Err(e) => return Err(format!("Cannot create staging root: {e}")),
        }
        Ok((destination, staging_root))
    }

    #[cfg(test)]
    fn begin(models: &Path, name: &str, identity: &AttemptIdentity) -> Result<Self, String> {
        let (destination, staging_root) = Self::check_roots(models, name)?;
        let _root = lock_staging_root(&staging_root)?;
        Self::create(&staging_root, destination, identity)
    }

    /// Callers hold the staging-root lock: between `mkdir` and the attempt's own lock
    /// the new directory is unregistered and unlocked, so it must not be observable
    /// by a removal (D61) in that window.
    fn create(
        staging_root: &Path,
        destination: PathBuf,
        identity: &AttemptIdentity,
    ) -> Result<Self, String> {
        let staging = fresh_attempt_path(staging_root)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|e| format!("Cannot create download attempt: {e}"))?;
        let (registration, _) = register(&staging)?;
        let payload = staging.join(PAYLOAD_DIR);
        let prepared = fs::DirBuilder::new()
            .mode(0o700)
            .create(&payload)
            .map_err(|e| format!("Cannot create download payload: {e}"))
            .and_then(|()| {
                write_marker(&staging, identity, STATE_IN_PROGRESS)
                    .map_err(|e| format!("Cannot record download attempt: {e}"))
            });
        let locked = prepared.and_then(|()| match DirLock::acquire(&staging, false) {
            Ok(Some(lock)) => Ok(lock),
            Ok(None) => Err("Download attempt is locked by another process".to_string()),
            Err(e) => Err(format!("Cannot lock download attempt: {e}")),
        });
        let lock = match locked {
            Ok(lock) => lock,
            Err(error) => {
                // Nothing was transferred into this fresh attempt yet.
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
        };
        Ok(Self {
            _lock: lock,
            _registration: registration,
            staging,
            payload,
            destination,
            identity: identity.clone(),
        })
    }

    /// D56: adopt a kept attempt for exactly this repo + commit, else start a new one.
    /// Returns `(attempt, adopted)`.
    fn prepare(
        models: &Path,
        name: &str,
        identity: &AttemptIdentity,
    ) -> Result<(Self, bool), String> {
        let (destination, staging_root) = Self::check_roots(models, name)?;
        // D56: one adopter at a time across processes (e.g. `make dev` beside an
        // installed app). D61: held through `create` too, so a removal never sees a
        // fresh attempt before it is registered and locked. Cost: a download waits
        // while another process (or a removal) holds the root; a root that cannot be
        // locked fails the download instead of creating an unguarded attempt.
        let root_lock = lock_staging_root(&staging_root)?;
        if let Some(attempt) = Self::adopt(&staging_root, &root_lock, &destination, identity) {
            return Ok((attempt, true));
        }
        Ok((Self::create(&staging_root, destination, identity)?, false))
    }

    /// Adoption is an optimization: any doubt about a candidate skips it (leaving it
    /// untouched) rather than failing the download.
    /// `_root` is the caller's staging-root lock, held across list -> lock candidate ->
    /// rename -> re-check -> marker write, so nobody else can observe a claimed attempt
    /// still `interrupted`.
    fn adopt(
        staging_root: &Path,
        _root: &DirLock,
        destination: &Path,
        identity: &AttemptIdentity,
    ) -> Option<Self> {
        let active = ACTIVE_ATTEMPTS.lock().ok()?.clone();
        let mut names: Vec<_> = fs::read_dir(staging_root)
            .ok()?
            .filter_map(|entry| entry.ok().map(|e| e.file_name()))
            .collect();
        names.sort();
        for name in names {
            // D61: a half-removed attempt is never resumed, whatever its marker says.
            if name
                .as_encoded_bytes()
                .starts_with(REMOVING_PREFIX.as_bytes())
            {
                continue;
            }
            let candidate = staging_root.join(&name);
            let Some(metadata) = real_dir(&candidate) else {
                continue;
            };
            let id = (metadata.dev(), metadata.ino());
            // Registered in this process: its transfer may still be running. Match
            // path *and* identity (as D53 does): a finished attempt's directory is
            // removed just before its registration drops, so a bare inode can be stale
            // and reused by an unrelated directory.
            if active.get(&candidate) == Some(&id) {
                continue;
            }
            // Locked: a live process (any instance) owns this attempt.
            let Ok(Some(lock)) = DirLock::acquire(&candidate, false) else {
                continue;
            };
            if lock.identity().ok() != Some(id) {
                continue;
            }
            let Ok(marker) = read_marker(&candidate) else {
                continue;
            };
            // `in_progress` (crash/abort, or a writer that lost its lock while a curl
            // child may live on) is never adopted, and a different commit is left for
            // the user: it cannot be mixed with this one.
            if marker.state != STATE_INTERRUPTED
                || marker.repo_id != identity.repo_id
                || marker.revision != identity.revision
                || real_dir(&candidate.join(PAYLOAD_DIR)).is_none()
            {
                continue;
            }
            let Ok(claimed) = fresh_attempt_path(staging_root) else {
                continue;
            };
            if rename_exclusive(&candidate, &claimed).is_err() {
                continue;
            }
            // The lock follows the directory, so its identity proves what moved.
            let moved = real_dir(&claimed).map(|m| (m.dev(), m.ino()));
            if moved != Some(id) {
                // Not provably the attempt we locked: put the name back, never adopt.
                let _ = rename_exclusive(&claimed, &candidate);
                continue;
            }
            let Ok((registration, _)) = register(&claimed) else {
                let _ = rename_exclusive(&claimed, &candidate);
                continue;
            };
            if write_marker(&claimed, identity, STATE_IN_PROGRESS).is_err() {
                drop(registration);
                let _ = rename_exclusive(&claimed, &candidate);
                continue;
            }
            return Some(Self {
                _lock: lock,
                _registration: registration,
                payload: claimed.join(PAYLOAD_DIR),
                staging: claimed,
                destination: destination.to_path_buf(),
                identity: identity.clone(),
            });
        }
        None
    }

    fn finish(
        self,
        transfer: Result<(), String>,
        rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
        cleanup: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<(), DownloadFailure> {
        // D22: a successful transfer callback alone is not payload evidence.
        let payload_empty = fs::read_dir(&self.payload)
            .map_err(|e| format!("Cannot inspect staging directory: {e}"))
            .and_then(|mut entries| {
                entries
                    .next()
                    .transpose()
                    .map(|first| first.is_none())
                    .map_err(|e| format!("Cannot inspect staging entry: {e}"))
            });
        let error = match transfer {
            Err(error) => {
                // D56: keep what was transferred unless there is provably nothing.
                if matches!(payload_empty, Ok(true)) {
                    error
                } else {
                    return Err(
                        match write_marker(&self.staging, &self.identity, STATE_INTERRUPTED) {
                            Ok(()) => DownloadFailure {
                                message: error,
                                resumable: true,
                            },
                            Err(marker_error) => DownloadFailure::plain(format!(
                                "{error}; partial download kept at {} but cannot be resumed \
                                 (marker update failed: {marker_error})",
                                self.staging.display()
                            )),
                        },
                    );
                }
            }
            Ok(()) => match payload_empty {
                Err(e) => e,
                Ok(true) => "Model promotion refused: empty staging directory".into(),
                // D22: only an exclusive rename publishes success. Cost: EXDEV fails;
                // retry on the same volume instead of copying or replacing existing data.
                Ok(false) => match rename(&self.payload, &self.destination) {
                    Ok(()) => {
                        // Published. Only the marker remains; a leftover shell stays
                        // `in_progress` (never adopted) and visible in the D53 inventory.
                        if let Err(e) = cleanup(&self.staging) {
                            eprintln!(
                                "model download: published, but attempt shell {} was not removed: {e}",
                                self.staging.display()
                            );
                        }
                        return Ok(());
                    }
                    Err(e) => format!("Model promotion failed: {e}"),
                },
            },
        };
        Err(DownloadFailure::plain(match cleanup(&self.staging) {
            Ok(()) => error,
            Err(cleanup_error) => format!(
                "{error}; staging cleanup failed ({}): {cleanup_error}",
                self.staging.display()
            ),
        }))
    }
}

#[cfg(target_os = "macos")]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings are alive and NUL-terminated for the syscall.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn rename_exclusive(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Exclusive model promotion requires macOS",
    ))
}

/// Runs `transfer(payload_dir, resumed)` inside a private attempt and publishes the
/// payload only on success. `resumed` is true when a kept attempt was adopted (D56).
pub(crate) async fn download<F, Fut>(
    models: PathBuf,
    name: String,
    identity: AttemptIdentity,
    transfer: F,
) -> Result<(), DownloadFailure>
where
    F: FnOnce(PathBuf, bool) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let (attempt, resumed) =
        tokio::task::spawn_blocking(move || Attempt::prepare(&models, &name, &identity))
            .await
            .map_err(|e| DownloadFailure::plain(format!("Download preparation task failed: {e}")))?
            .map_err(DownloadFailure::plain)?;
    // D22: a dropped task may leave this private attempt, never a catalog entry.
    // No Drop deletion: a child may still be exiting. Its marker stays `in_progress`,
    // so it is never adopted (D56) — it remains for the user/inventory.
    let result = transfer(attempt.payload.clone(), resumed).await;
    tokio::task::spawn_blocking(move || {
        attempt.finish(result, rename_exclusive, |p| fs::remove_dir_all(p))
    })
    .await
    .map_err(|e| DownloadFailure::plain(format!("Download finalization task failed: {e}")))?
}

#[cfg(test)]
pub(crate) mod tests;
