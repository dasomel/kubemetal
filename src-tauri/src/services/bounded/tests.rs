//! #403: every kubectl here is a shell stand-in; no cluster or network beyond loopback.
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::services::process::pid_is_alive;
use crate::test_wait::{eventually, HANG_LIMIT};

/// A directory with a `kubectl` that runs `script`; `$DIR` in it is that directory.
pub(crate) struct StandIn(pub(crate) PathBuf);

impl StandIn {
    pub(crate) fn new(script: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("km-kubectl-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o755)
            .open(dir.join("kubectl"))
            .unwrap();
        write!(file, "#!/bin/sh\nDIR='{}'\n{script}\n", dir.display()).unwrap();
        Self(dir)
    }

    pub(crate) fn kubectl(&self) -> Kubectl {
        Kubectl::at(self.0.join("kubectl"))
    }

    pub(crate) fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    pub(crate) fn pid(&self, file: &str) -> Option<u32> {
        self.file(file).trim().parse().ok()
    }

    /// Repeats `run` with a longer limit until the stand-in got as far as [`HANG`] before it
    /// was cut (a busy host may not have started it), then waits until nothing of it is left.
    pub(crate) async fn cut<T, F: std::future::Future<Output = T>>(
        &self,
        run: impl Fn(Duration) -> F,
    ) -> T {
        let mut limit = Duration::from_millis(500);
        loop {
            let out = tokio::time::timeout(HANG_LIMIT, run(limit))
                .await
                .expect("never returned");
            if let (Some(command), Some(plugin)) = (self.pid("kubectl.pid"), self.pid("plugin.pid"))
            {
                assert!(!pid_is_alive(command), "reaped before returning");
                eventually("the login plugin ends", || {
                    (!pid_is_alive(plugin)).then_some(())
                })
                .await;
                return out;
            }
            limit *= 2;
            assert!(limit < HANG_LIMIT);
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Never ends, with a grandchild as a login plugin that waits for input.
pub(crate) const HANG: &str =
    "sleep 300 &\necho $! > \"$DIR/plugin.pid\"\necho $$ > \"$DIR/kubectl.pid\"\nwait";

/// What the frontend gets for a run that was cut.
pub(crate) fn cut_body(error: &str) -> serde_json::Value {
    let body = error.strip_prefix(TIMEOUT_PREFIX).expect(error);
    serde_json::from_str(body).unwrap()
}

fn timed_out(run: Result<Output, RunError>) -> Vec<u8> {
    match run {
        Err(RunError::TimedOut { stdout, .. }) => stdout,
        other => panic!("not cut: {other:?}"),
    }
}

#[tokio::test]
async fn a_hang_is_cut_and_leaves_nothing() {
    let stand = StandIn::new(HANG);
    let run = stand
        .cut(|limit| {
            let kubectl = stand.kubectl();
            async move { kubectl.run(["get"], None, limit).await }
        })
        .await;
    assert_eq!(timed_out(run), b"");
    // Without a grandchild too.
    let stand = StandIn::new("exec sleep 300");
    let run = stand
        .kubectl()
        .run(["get"], None, Duration::from_millis(200))
        .await;
    timed_out(run);
}

#[tokio::test]
async fn a_slow_answer_within_the_limit_is_kept_and_input_arrives_whole() {
    let stand = StandIn::new("sleep 0.3\ncat > \"$DIR/stdin\"\necho out\necho err >&2");
    let input = vec![b'x'; 1 << 20];
    let out = stand
        .kubectl()
        .run(["apply"], Some(&input), HANG_LIMIT)
        .await
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        (out.stdout, out.stderr),
        (b"out\n".to_vec(), b"err\n".to_vec())
    );
    assert_eq!(std::fs::read(stand.0.join("stdin")).unwrap(), input);
}

/// A login plugin that says something as it is told to stop is still heard.
#[tokio::test]
async fn what_is_said_while_stopping_is_kept() {
    let stand = StandIn::new(&format!("trap 'echo late; exit' TERM\n{HANG}"));
    let run = stand
        .cut(|limit| {
            let kubectl = stand.kubectl();
            async move { kubectl.run(["apply"], None, limit).await }
        })
        .await;
    assert_eq!(timed_out(run), b"late\n");
}

/// A kubectl that does not read its input does not keep the limit from ending it.
#[tokio::test]
async fn a_blocked_write_of_the_input_is_cut_too() {
    let stand = StandIn::new(HANG);
    let input = vec![b'x'; 1 << 20];
    let run = stand
        .cut(|limit| {
            let (stand, input) = (&stand, &input);
            async move { stand.kubectl().run(["apply"], Some(input), limit).await }
        })
        .await;
    timed_out(run);
}

#[tokio::test]
async fn input_that_was_not_taken_is_not_success() {
    let input = vec![b'x'; 1 << 20];
    let failed = StandIn::new("echo why >&2\nexit 1");
    let out = failed
        .kubectl()
        .run(["apply"], Some(&input), HANG_LIMIT)
        .await
        .unwrap();
    assert_eq!(out.stderr, b"why\n");
    let ignored = StandIn::new("exit 0");
    let run = ignored
        .kubectl()
        .run(["apply"], Some(&input), HANG_LIMIT)
        .await;
    assert!(matches!(run, Err(RunError::Io(_))), "{run:?}");
}

#[test]
fn a_cut_write_reports_what_was_said_without_secrets_and_a_read_does_not() {
    let said = b"deployment.apps/mlflow configured\n\ntoken=Zq1Zq2\n";
    for op in [Op::Apply, Op::Delete] {
        let body = cut_body(&timeout_error(
            op,
            "c/ns",
            WRITE_LIMIT,
            "kubectl get x",
            said,
        ));
        let reported = body["reported"].as_str().unwrap();
        assert!(reported.starts_with("deployment.apps/mlflow configured; "));
        assert!(!reported.contains("Zq1"), "{reported}");
        assert_eq!(
            (&body["target"], &body["seconds"], &body["check"]),
            (&"c/ns".into(), &600.into(), &"kubectl get x".into())
        );
    }
    for op in [Op::Read, Op::Contexts, Op::Probe] {
        let body = cut_body(&timeout_error(op, "c", READ_LIMIT, "check", said));
        assert_eq!(body["reported"], "");
    }
}

/// Each limit leaves what kubectl itself bounds the time to report it.
#[test]
fn the_limits_are_above_the_timeouts_inside_them() {
    let secs = Duration::from_secs;
    assert!(READ_LIMIT > secs(15));
    assert!(REQUEST_READ_LIMIT > secs(30));
    assert!(WRITE_LIMIT > secs(120));
    assert!(PROBE_LIMIT > secs(60 + 120 + 10));
}

/// The code of a Rust file that is not test code, without comments.
fn code(path: &std::path::Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    let end = text
        .find("#[cfg(test)]\nmod ")
        .into_iter()
        .chain(text.find("#[cfg(test)]\npub(crate) mod "))
        .min()
        .unwrap_or(text.len());
    text[..end]
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn rust_files(dir: &std::path::Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                rust_files(&path, found);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            found.push(path);
        }
    }
}

/// A new way to reach `kubectl` fails here: use [`Kubectl`], or list it with its reason.
#[test]
fn kubectl_is_named_only_where_listed() {
    // (file, times `"kubectl"` appears, reason)
    const RUST: [(&str, usize, &str); 4] = [
        (
            "services/bounded.rs",
            1,
            "Kubectl::find: the bounded runner",
        ),
        (
            "commands/port_forward.rs",
            1,
            "port-forward runs until stopped; its start is bounded by the proof limit",
        ),
        (
            "commands/port_forward/external.rs",
            1,
            "a process name, not run",
        ),
        (
            "commands/port_forward/owner.rs",
            1,
            "a process name, not run",
        ),
    ];
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut found: Vec<(String, usize)> = files
        .iter()
        .filter_map(|path| {
            let times = code(path).matches("\"kubectl\"").count();
            let name = path.strip_prefix(&src).unwrap().display().to_string();
            (times > 0).then_some((name, times))
        })
        .collect();
    found.sort();
    let mut listed: Vec<(String, usize)> = RUST
        .iter()
        .map(|(file, times, _)| (file.to_string(), *times))
        .collect();
    listed.sort();
    assert_eq!(found, listed);
}

/// The scripts the app runs and waits for: each `kubectl` run in them is listed.
#[test]
fn scripts_the_app_waits_for_run_only_the_listed_kubectl() {
    const RUNS: [(&str, &[&str]); 3] = [
        // Local files only: no cluster, no kubeconfig login.
        ("k8s/render.sh", &["kubectl kustomize \"$OVERLAY\""]),
        // The app's own VM (certificate login); an unanswered request is bounded.
        (
            "airgap/install_from_airgap.sh",
            &["if ! kubectl --context \"$KUBE_CONTEXT\" --request-timeout=120s apply -f \"$STACK_MANIFEST\"; then"],
        ),
        ("airgap/download_airgap_bundle.sh", &[]),
    ];
    let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts");
    for (script, listed) in RUNS {
        let text = std::fs::read_to_string(scripts.join(script)).unwrap();
        let found: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| {
                let line = line.strip_prefix("if ! ").unwrap_or(line);
                line.starts_with("kubectl ") || line.contains("$(kubectl ")
            })
            .collect();
        assert_eq!(found, listed, "{script}");
    }
}
