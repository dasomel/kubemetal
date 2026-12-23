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
