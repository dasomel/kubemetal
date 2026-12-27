//! Waits for tests that start real processes or threads (#359).
use std::time::Duration;

/// How long a test waits for something that must happen. It only turns a hang into a failure,
/// so it is far above what a busy host needs (10 s was not enough at load average 255). Child
/// processes a test waits on live longer (300 s): their own exit can never satisfy a wait.
pub(crate) const HANG_LIMIT: Duration = Duration::from_secs(120);

/// Polls until `found` returns a value, blocking the thread.
pub(crate) fn wait_for<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + HANG_LIMIT;
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// [`wait_for`] that lets the runtime's other tasks run.
pub(crate) async fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + HANG_LIMIT;
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Runs `work` with tokio's clock frozen, so no timer can finish it: it has to end by itself.
/// Fails after [`HANG_LIMIT`]. Needs a current-thread runtime.
pub(crate) async fn without_timers<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    tokio::time::pause();
    let (release, held) = std::sync::mpsc::channel::<()>();
    // An unfinished blocking task stops the paused clock from advancing on its own.
    let hold = tokio::task::spawn_blocking(move || held.recv_timeout(HANG_LIMIT));
    let out = tokio::select! {
        biased;
        out = work => out,
        _ = hold => panic!("never without a timer: {what}"),
    };
    drop(release);
    tokio::time::resume();
    out
}

/// A child of this test, killed and reaped on drop, so that a failed assertion leaves nothing.
pub(crate) struct ChildGuard(pub(crate) std::process::Child);

impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Neither call signals a pid that was already waited for.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Kills what is left of a process group this test created, on drop.
pub(crate) struct GroupKill(pub(crate) u32);

impl GroupKill {
    /// Once the group is seen gone its number may be reused: stop watching it.
    pub(crate) fn disarm_if_gone(self) {
        if crate::services::process::process_group_is_empty(self.0) {
            std::mem::forget(self);
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if !crate::services::process::process_group_is_empty(self.0) {
            unsafe { libc::kill(-(self.0 as i32), libc::SIGKILL) };
        }
    }
}
