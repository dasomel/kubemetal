//! #387: that a port answers says nothing about who answers. A forward is accepted when its
//! own child says it is listening on the address every local URL uses.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// How long `kubectl` gets to say it is forwarding.
pub(super) const READY_LIMIT: Duration = Duration::from_secs(10);

pub(super) struct Proof {
    ready: oneshot::Receiver<()>,
    error: Arc<Mutex<String>>,
    stderr: Option<JoinHandle<()>>,
}

/// Calls `line` for each line until the pipe closes.
async fn drain(pipe: impl AsyncRead + Unpin, mut line: impl FnMut(&str)) {
    let mut reader = BufReader::new(pipe);
    let mut bytes = Vec::new();
    while matches!(reader.read_until(b'\n', &mut bytes).await, Ok(n) if n > 0) {
        line(String::from_utf8_lossy(&bytes).trim_end());
        bytes.clear();
    }
}

/// Takes the child's output and reads it for as long as the child keeps it open: `kubectl`
/// writes a line for each connection and would block on a full pipe.
pub(super) fn watch(child: &mut Child, port: u16) -> Proof {
    let (said, ready) = oneshot::channel();
    if let Some(stdout) = child.stdout.take() {
        // `[::1]` alone is not enough: kubectl goes on when only that address could be bound.
        let expected = format!("Forwarding from 127.0.0.1:{port} ");
        let mut said = Some(said);
        tokio::spawn(drain(stdout, move |line| {
            if line.starts_with(&expected) {
                if let Some(said) = said.take() {
                    let _ = said.send(());
                }
            }
        }));
    }
    let error = Arc::new(Mutex::new(String::new()));
    let last = error.clone();
    let stderr = child.stderr.take().map(|pipe| {
        tokio::spawn(drain(pipe, move |line| {
            if let Ok(mut last) = last.lock() {
                if !line.is_empty() {
                    *last = line.chars().take(300).collect();
                }
            }
        }))
    });
    Proof {
        ready,
        error,
        stderr,
    }
}

impl Proof {
    pub(super) async fn wait(self, limit: Duration) -> Result<(), String> {
        let reason = match tokio::time::timeout(limit, self.ready).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(_)) => {
                // The child closed its output; its last words are usually why.
                if let Some(stderr) = self.stderr {
                    let _ = tokio::time::timeout(Duration::from_secs(1), stderr).await;
                }
                "it ended without saying it is forwarding".to_string()
            }
            Err(_) => format!("no 'Forwarding from' line within {} s", limit.as_secs_f32()),
        };
        let error = self.error.lock().map(|e| e.clone()).unwrap_or_default();
        Err(if error.is_empty() {
            reason
        } else {
            format!("{reason}: {error}")
        })
    }
}
