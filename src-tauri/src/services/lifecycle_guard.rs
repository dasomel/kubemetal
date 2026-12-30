use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::services::process::process_start_time;

const IDLE: u8 = 0;

/// Another app instance holds the record lock for the length of a read and a write. The paths
/// that cannot await (hand-over, drop) try for this long and give up.
const PASSING_USE: Duration = Duration::from_millis(100);

/// D36: Colima lifecycle commands cannot overlap because Colima itself is not reentrant.
/// The atomic token rejects rather than queues a second command; adding a new mutation
/// requires a new `Operation` variant, with removal by dropping `LifecycleGuard`.
///
/// #412: a `colima` command outlives the app that started it, so the change under way is also
/// on record in a file: a later run of the app, or a second one, refuses while the process
/// there lives.
static IN_FLIGHT_OPERATION: AtomicU8 = AtomicU8::new(IDLE);

#[derive(Clone, Copy)]
pub enum Operation {
    StartCluster = 1,
    StopCluster = 2,
}

impl Operation {
    const fn as_u8(self) -> u8 {
        self as u8
    }

    const fn name(self) -> &'static str {
        match self {
            Self::StartCluster => "start_cluster",
            Self::StopCluster => "stop_cluster",
        }
    }

    const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::StartCluster),
            2 => Some(Self::StopCluster),
            _ => None,
        }
    }
}

/// The process a change is running in: the app's own from the claim until `colima` is spawned,
/// then `colima`'s. The start time tells it from a later process with the same pid.
#[derive(Serialize, Deserialize)]
struct Record {
    pid: u32,
    start_time: u64,
    operation: String,
    /// The pid is the claiming app's own, not yet a `colima`'s.
    #[serde(default)]
    claim: bool,
}

/// Whether a live process is the recorded one, by its start time.
fn same_process(recorded: u64, observed: Option<u64>) -> bool {
    observed.is_none_or(|at| at == recorded)
}

/// A code the screen translates (D31): nothing failed, something still runs.
fn busy(operation: &str) -> String {
    format!("colima_busy:{operation}")
}

/// Whether `pid` is a process of this user. One of another user is not a `colima` of ours.
fn is_ours(pid: u32) -> bool {
    // SAFETY: signal 0 only checks; 0 and negative pids would address groups.
    pid > 1 && pid <= i32::MAX as u32 && unsafe { libc::kill(pid as i32, 0) } == 0
}

/// The record of a process that still runs. No record, or one whose process is gone or started
/// at another time, is `None`. A record that cannot be read may stand for a running `colima`,
/// so it is an error, which names the file: deleting it is the way out.
fn holder(path: &Path) -> Result<Option<Record>, String> {
    let unreadable = || format!("colima_record:{}", path.display());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    let mut record: Record = serde_json::from_str(&text).map_err(|_| unreadable())?;
    // The screen translates the operations it knows (D31).
    let known = [Operation::StartCluster, Operation::StopCluster].map(Operation::name);
    if !known.contains(&record.operation.as_str()) {
        record.operation = "other".into();
    }
    let lives = is_ours(record.pid)
        // A live process whose start time is not learned is taken to be the recorded one.
        && same_process(record.start_time, process_start_time(record.pid));
    Ok(lives.then_some(record))
}

/// Nothing is started without the record: a code the screen translates (D31).
fn unwritable(path: &Path, why: impl std::fmt::Display) -> String {
    format!("colima_record_write:{}: {why}", path.display())
}

/// Another app instance holds the record lock: a code the screen translates (D31).
const BUSY_RECORD: &str = "colima_record_busy:";

pub fn is_record_busy(error: &str) -> bool {
    error.starts_with(BUSY_RECORD)
}

/// Runs `work` while no other app process reads or writes the record. The lock is held only for
/// that long and, being close-on-exec, is in no child. It is never waited for without end: a
/// frozen instance that holds it gets `work` refused after `patience`.
fn locked<T>(
    path: &Path,
    patience: Duration,
    work: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let failed = |e| unwritable(path, e);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let lock = File::options()
        .create(true)
        .append(true)
        .open(path.with_extension("lock"))
        .map_err(failed)?;
    let since = Instant::now();
    // SAFETY: the descriptor is open; closing it at the end of this function unlocks.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(failed(error));
        }
        if since.elapsed() >= patience {
            return Err(format!("{BUSY_RECORD}{}", path.display()));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    work()
}

/// Puts `pid` on record, whole or not at all.
fn write(path: &Path, operation: Operation, pid: u32, claim: bool) -> Result<(), String> {
    let failed = |e| unwritable(path, e);
    let start_time = process_start_time(pid)
        .ok_or_else(|| unwritable(path, format!("start time of process {pid} is not known")))?;
    let record = Record {
        pid,
        start_time,
        operation: operation.name().into(),
        claim,
    };
    let next = path.with_extension("next");
    let text = serde_json::to_string(&record).map_err(|e| unwritable(path, e))?;
    std::fs::write(&next, text).map_err(failed)?;
    std::fs::rename(&next, path).map_err(failed)
}

pub struct LifecycleGuard {
    record: PathBuf,
}

impl LifecycleGuard {
    /// The claim passes to the spawned `colima`, which may outlive the app.
    pub fn record_child(&self, operation: Operation, pid: u32) {
        let path = &self.record;
        // A command that has ended already has nothing to protect.
        if let Err(e) = locked(path, PASSING_USE, || write(path, operation, pid, false)) {
            eprintln!("[lifecycle] colima (pid {pid}) is not on record: {e}");
        }
    }
}

impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        // The record goes unless it names a `colima` that still runs: the guard can be dropped
        // with the app's runtime while its command goes on.
        let path = &self.record;
        let _ = locked(path, PASSING_USE, || {
            let other = holder(path)?.filter(|r| r.pid != std::process::id());
            if other.is_none() {
                let _ = std::fs::remove_file(path);
            }
            Ok(())
        });
        IN_FLIGHT_OPERATION.store(IDLE, Ordering::Release);
    }
}

/// Takes the guard and claims the record for this process, so that a second app refuses from
/// here on, before `colima` is spawned. One attempt at the record: whoever can await retries a
/// busy one ([`is_record_busy`]).
pub fn acquire(operation: Operation, record: &Path) -> Result<LifecycleGuard, String> {
    if let Err(in_flight) = IN_FLIGHT_OPERATION.compare_exchange(
        IDLE,
        operation.as_u8(),
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        let in_flight =
            Operation::from_u8(in_flight).expect("lifecycle guard contains a registered operation");
        return Err(busy(in_flight.name()));
    }
    let claimed = locked(record, Duration::ZERO, || match holder(record)? {
        // Our own claim without the token is one whose removal failed.
        Some(other) if other.pid != std::process::id() => Err(busy(&other.operation)),
        _ => write(record, operation, std::process::id(), true),
    });
    if let Err(refused) = claimed {
        IN_FLIGHT_OPERATION.store(IDLE, Ordering::Release);
        return Err(refused);
    }
    Ok(LifecycleGuard {
        record: record.to_path_buf(),
    })
}

#[derive(Debug, PartialEq)]
pub struct Running {
    pub operation: String,
    /// `None` while the record is a claim that names no `colima` yet.
    pub pid: Option<u32>,
    /// Unix seconds.
    pub start_time: u64,
}

/// The change a recorded `colima` is still making, started by this run of the app or an earlier
/// one. An unreadable record says nothing here; [`acquire`] reports it.
pub fn running(record: &Path) -> Option<Running> {
    let held = holder(record).ok().flatten()?;
    (held.pid != std::process::id()).then_some(Running {
        pid: (!held.claim).then_some(held.pid),
        operation: held.operation,
        start_time: held.start_time,
    })
}

/// Tests that take the guard go one at a time.
#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::TEST_LOCK;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::{Path, PathBuf};

    /// A record of this test run's own, never the user's.
    fn record() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "km-guard-{}-{n}/colima-test.json",
            std::process::id()
        ))
    }

    #[test]
    fn second_acquire_reports_the_in_flight_operation() {
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let _first = super::acquire(super::Operation::StartCluster, &record())
            .expect("first acquire succeeds");

        let result = super::acquire(super::Operation::StopCluster, &record());
        assert!(matches!(
            result,
            Err(ref error) if error == "colima_busy:start_cluster"
        ));
    }

    #[test]
    fn dropping_the_guard_allows_a_subsequent_acquire() {
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let first = super::acquire(super::Operation::StartCluster, &record())
            .expect("first acquire succeeds");
        drop(first);

        super::acquire(super::Operation::StopCluster, &record())
            .expect("guard is released after drop");
    }

    #[test]
    fn unwinding_a_held_scope_releases_the_guard() {
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _guard = super::acquire(super::Operation::StartCluster, &record())
                .expect("first acquire succeeds");
            panic!("simulate lifecycle command panic");
        }));

        assert!(result.is_err());
        super::acquire(super::Operation::StopCluster, &record())
            .expect("guard is released while unwinding");
    }

    fn write(record: &Path, pid: u32, start_time: u64) {
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        let text =
            format!(r#"{{"pid":{pid},"start_time":{start_time},"operation":"start_cluster"}}"#);
        std::fs::write(record, text).unwrap();
    }

    /// Another process of this user that lives until the guard it returns is dropped.
    fn other() -> (crate::test_wait::ChildGuard, u32, u64) {
        let child = crate::test_wait::ChildGuard(
            std::process::Command::new("sleep")
                .arg("300")
                .spawn()
                .unwrap(),
        );
        let pid = child.id();
        let started = crate::services::process::process_start_time(pid).expect("start time");
        (child, pid, started)
    }

    /// #412 D1: a `colima` of an earlier app run, or of a second app, is still a change under
    /// way; a record whose process is gone, or whose pid is someone else's by now, is not.
    #[test]
    fn a_record_of_a_live_process_refuses_and_a_stale_one_does_not() {
        use super::{acquire, running, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let (child, pid, started) = other();
        write(&record, pid, started);
        for next in [Operation::StartCluster, Operation::StopCluster] {
            let refused = acquire(next, &record).map(drop);
            assert_eq!(refused, Err("colima_busy:start_cluster".into()));
        }
        assert_eq!(
            running(&record).map(|run| (run.operation, run.pid)),
            Some(("start_cluster".into(), Some(pid)))
        );
        assert!(record.exists(), "a refusal keeps the record");

        // The same pid started at another time is another process.
        write(&record, pid, started - 100);
        assert_eq!(running(&record), None);
        drop(acquire(Operation::StopCluster, &record).expect("reused pid"));

        write(&record, pid, started);
        drop(child);
        assert_eq!(running(&record), None);
        drop(acquire(Operation::StopCluster, &record).expect("ended process"));
    }

    /// A change that holds the guard is on record from the start, so that a second app sees it
    /// before `colima` is even spawned; the record goes with the guard, unless the `colima` it
    /// names still runs.
    #[test]
    fn the_record_is_claimed_at_once_and_outlives_the_guard_only_with_its_process() {
        use super::{acquire, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let guard = acquire(Operation::StartCluster, &record).expect("free");
        let claim = std::fs::read_to_string(&record).expect("claimed");
        assert!(
            claim.contains(&format!("\"pid\":{}", std::process::id())),
            "{claim}"
        );
        drop(guard);
        assert!(!record.exists());

        let guard = acquire(Operation::StartCluster, &record).expect("free");
        let (child, pid, _) = other();
        guard.record_child(Operation::StartCluster, pid);
        drop(guard);
        assert!(record.exists(), "the process still runs");
        assert!(acquire(Operation::StopCluster, &record).is_err());
        drop(child);
        drop(acquire(Operation::StopCluster, &record).expect("ended"));
        assert!(!record.exists());
    }

    /// #419: until `colima` is spawned the record holds the claiming app's own pid, which is not
    /// a `colima` to show or end.
    #[test]
    fn a_claim_names_no_process_until_colima_takes_it_over() {
        use super::{acquire, running, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let guard = acquire(Operation::StartCluster, &record).expect("free");
        let claim = std::fs::read_to_string(&record).unwrap();
        assert!(claim.contains(r#""claim":true"#), "{claim}");

        // The same claim as a second instance of the app reads it.
        let (child, pid, _) = other();
        let started = crate::services::process::process_start_time(pid).unwrap();
        let mine = format!(r#""pid":{}"#, std::process::id());
        let theirs = claim.replace(&mine, &format!(r#""pid":{pid}"#));
        let theirs: serde_json::Value = serde_json::from_str(&theirs).unwrap();
        let mut theirs = theirs.as_object().unwrap().clone();
        theirs.insert("start_time".into(), started.into());
        std::fs::write(&record, serde_json::to_string(&theirs).unwrap()).unwrap();
        let seen = running(&record).expect("under way");
        assert_eq!((seen.operation.as_str(), seen.pid), ("start_cluster", None));

        guard.record_child(Operation::StartCluster, pid);
        assert_eq!(running(&record).and_then(|run| run.pid), Some(pid));
        drop(child);
    }

    /// A frozen instance that holds the lock: the hand-over and the drop, which cannot await,
    /// give up soon.
    #[test]
    fn a_held_lock_holds_up_neither_the_hand_over_nor_the_drop_for_long() {
        use super::{acquire, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let guard = acquire(Operation::StartCluster, &record).expect("free");
        let lock = std::fs::File::create(record.with_extension("lock")).unwrap();
        // SAFETY: the descriptor is open; it is closed when `lock` is dropped.
        let held = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) };
        assert_eq!(held, 0);
        let since = std::time::Instant::now();
        guard.record_child(Operation::StartCluster, std::process::id());
        drop(guard);
        let took = since.elapsed();
        // Two tries of 100 ms; the margin is for a loaded machine.
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
        drop(lock);
        drop(acquire(Operation::StopCluster, &record).expect("the token is free"));
    }

    /// A claim of this process without the token is one whose removal failed: no reason to
    /// refuse.
    #[test]
    fn the_apps_own_stale_claim_refuses_no_new_start() {
        use super::{acquire, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let own = std::process::id();
        let started = crate::services::process::process_start_time(own).unwrap();
        write(&record, own, started);
        drop(acquire(Operation::StartCluster, &record).expect("our own claim"));
    }

    /// An unreadable record may stand for a running `colima`, so nothing is started, and the
    /// refusal names the file, which is the way out.
    #[test]
    fn an_unreadable_record_refuses_and_names_the_file() {
        use super::{acquire, running, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "half a rec").unwrap();
        let refused = acquire(Operation::StartCluster, &record).map(drop);
        assert_eq!(refused, Err(format!("colima_record:{}", record.display())));
        assert_eq!(running(&record), None);
        assert!(record.exists());
    }

    /// Two app instances reading and writing the record do so one at a time.
    #[test]
    fn the_record_is_read_and_written_by_one_at_a_time() {
        let record = record();
        let (first_in, first_entered) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (second_in, second_entered) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let record = &record;
            scope.spawn(move || {
                super::locked(record, crate::test_wait::HANG_LIMIT, || {
                    first_in.send(()).unwrap();
                    held.recv().ok();
                    Ok(())
                })
            });
            first_entered.recv().unwrap();
            scope.spawn(move || {
                super::locked(record, crate::test_wait::HANG_LIMIT, || {
                    second_in.send(()).unwrap();
                    Ok(())
                })
            });
            let meanwhile = second_entered.recv_timeout(std::time::Duration::from_millis(300));
            release.send(()).unwrap();
            assert!(meanwhile.is_err(), "both inside at once");
            second_entered.recv().unwrap();
        });
    }

    /// A live process whose start time is not learned may be the recorded `colima`.
    #[test]
    fn a_process_with_an_unknown_start_time_is_taken_to_be_the_recorded_one() {
        assert!(super::same_process(7, None));
        assert!(super::same_process(7, Some(7)));
        assert!(!super::same_process(7, Some(8)));
    }

    /// D31: what the screen cannot translate is not passed on, and neither is an OS error.
    #[test]
    fn an_unknown_operation_and_an_unwritable_record_are_codes() {
        use super::{acquire, running, Operation};
        let _test_lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let record = record();
        let (_child, pid, started) = other();
        write(&record, pid, started);
        let text = std::fs::read_to_string(&record).unwrap();
        std::fs::write(&record, text.replace("start_cluster", "delete_cluster")).unwrap();
        let refused = acquire(Operation::StartCluster, &record).map(drop);
        assert_eq!(refused, Err("colima_busy:other".into()));
        assert_eq!(
            running(&record).map(|run| run.operation),
            Some("other".into())
        );

        // A file where the directory should be.
        let blocked = record.parent().unwrap().join("colima-test.json.d");
        std::fs::write(&blocked, "").unwrap();
        let refused = acquire(Operation::StartCluster, &blocked.join("colima.json")).map(drop);
        let why = refused.unwrap_err();
        assert!(why.starts_with("colima_record_write:"), "{why}");
    }
}
