//! #403: every kubectl here is a shell stand-in; no cluster or network beyond loopback.
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::services::process::{external_command_at, pid_is_alive, process_group_is_empty};
use crate::test_wait::{eventually, GroupKill, HANG_LIMIT};
use std::os::unix::process::CommandExt;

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

/// Stderr of failed writes, recorded from kubectl 1.38 against a stand-in API server.
pub(crate) const DENIED: &str = "Error from server: error when creating \"STDIN\": admission webhook \"validate.kyverno.svc-fail\" denied the request: \n\nresource Service/default/denied was blocked due to the following policies \n\nrequire-labels:\n  check-labels: 'validation error: label app.kubernetes.io/name is required. rule\n    check-labels failed at path /metadata/labels/app.kubernetes.io/name/'";
pub(crate) const THREE_FORBIDDEN: &str = "Error from server (Forbidden): error when creating \"STDIN\": configmaps \"a\" is forbidden: User \"dev\" cannot create resource \"configmaps\" in API group \"\" in the namespace \"default\"\nError from server (Forbidden): error when creating \"STDIN\": configmaps \"b\" is forbidden: User \"dev\" cannot create resource \"configmaps\" in API group \"\" in the namespace \"default\"\nError from server (Forbidden): error when creating \"STDIN\": configmaps \"c\" is forbidden: User \"dev\" cannot create resource \"configmaps\" in API group \"\" in the namespace \"default\"";
pub(crate) const INVALID: &str = "The Service \"invalid\" is invalid: \n* spec.ports[0].port: Invalid value: 70000: must be between 1 and 65535, inclusive\n* spec.ports[0].protocol: Unsupported value: \"XXX\": supported values: \"SCTP\", \"TCP\", \"UDP\"";
/// A closed port: client-go's retry line, then what happened.
pub(crate) const RETRY: &str = "E1229 01:38:12.484006   90157 memcache.go:381] \"Couldn't get current server API group list\" err=\"Get \\\"http://127.0.0.1:1/api?timeout=32s\\\": dial tcp 127.0.0.1:1: connect: connection refused\"";
pub(crate) const REFUSED: &str = "error: unable to recognize \"STDIN\": Get \"http://127.0.0.1:1/api?timeout=32s\": dial tcp 127.0.0.1:1: connect: connection refused";

/// A script that fails after printing `stderr`.
pub(crate) fn fails_saying(stderr: &str) -> String {
    format!("cat >/dev/null 2>&1\ncat >&2 <<'END'\n{stderr}\nEND\nexit 1")
}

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
            (&"c/ns".into(), &900.into(), &"kubectl get x".into())
        );
    }
    for op in [Op::Read, Op::Contexts, Op::Probe] {
        let body = cut_body(&timeout_error(op, "c", READ_LIMIT, "check", said));
        assert_eq!(body["reported"], "");
    }
}

/// Each limit is above one request as long as kubectl allows it.
#[test]
fn the_limits_are_above_the_timeouts_inside_them() {
    let secs = Duration::from_secs;
    assert!(READ_LIMIT > secs(15));
    assert!(REQUEST_READ_LIMIT > secs(30));
    assert!(WRITE_LIMIT > secs(120));
    assert!(PROBE_LIMIT > secs(60 + 120 + 10));
}

/// Pasted into a shell, each argument is the one that was asked about, whatever is in it.
#[test]
fn a_check_command_quotes_every_argument_for_a_shell() {
    let names = [
        "prod (eu)",
        "it's",
        "$(x)",
        "`y`",
        "a;b|c&d",
        "",
        "$'",
        "gke_p_eu-1.c@d:e/f",
    ];
    let command = check_command(&names);
    let arguments = command.strip_prefix("kubectl ").unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("printf '%s\\n' {arguments}")])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        names.map(|n| format!("{n}\n")).concat(),
        "{command}"
    );
    assert_eq!(
        check_command(&["--context", "colima-kubemetal", "get", "deploy,svc"]),
        "kubectl --context colima-kubemetal get deploy,svc"
    );
}

/// The code of a Rust file that is not test code, without comments.
fn code(text: &str) -> String {
    let mut kept = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line == "#[cfg(test)]" {
            if let Some(item) =
                lines.next_if(|next| next.trim_start_matches("pub(crate) ").starts_with("mod "))
            {
                // A module body ends at the first brace in the first column (rustfmt).
                if item.ends_with('{') {
                    lines.by_ref().find(|line| *line == "}");
                }
                continue;
            }
        }
        if !line.trim_start().starts_with("//") {
            kept.push(line);
        }
    }
    kept.join("\n")
}

#[test]
fn code_after_a_test_module_is_still_read() {
    let text = "a\n#[cfg(test)]\nmod t {\n    b\n}\nc\n#[cfg(test)]\npub(crate) mod u;\nd";
    assert_eq!(code(text), "a\nc\nd");
}

/// The lines of a shell script that run `kubectl`: where a command can start.
fn kubectl_runs(script: &str) -> Vec<&str> {
    script
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            ["|", "&", ";", "$(", "`", "{ ", "("]
                .iter()
                .fold(vec![*line], |parts, at| {
                    parts.iter().flat_map(|part| part.split(at)).collect()
                })
                .into_iter()
                .any(|part| {
                    let command = part.split_whitespace().find(|word| {
                        let keyword = ["if", "then", "else", "elif", "!", "while", "do", "exec"];
                        !keyword.contains(word) && !word.contains('=')
                    });
                    command == Some("kubectl")
                })
        })
        .collect()
}

#[test]
fn a_kubectl_run_is_found_wherever_a_command_starts() {
    for run in [
        "kubectl get x",
        "if ! kubectl apply -f a; then",
        "a | kubectl apply -f -",
        "  | kubectl --context c apply -f -",
        "a && kubectl get x",
        "x=\"$(kubectl get x)\"",
        "k() { kubectl \"$@\"; }",
        "KUBECONFIG=a kubectl get x",
    ] {
        assert_eq!(kubectl_runs(run), [run.trim()]);
    }
    for other in ["# kubectl get x", "command -v kubectl", "echo use kubectl"] {
        assert!(kubectl_runs(other).is_empty(), "{other}");
    }
}

fn files(dir: &std::path::Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" && name != "__pycache__" {
                files(&path, found);
            }
        } else if !name.ends_with("tests.rs") && !name.starts_with("test_") {
            found.push(path);
        }
    }
}

/// `(file, count)` for every file under `dir` where `count` is not zero.
fn counted(dir: &std::path::Path, count: impl Fn(&str, &str) -> usize) -> Vec<(String, usize)> {
    let mut all = Vec::new();
    files(dir, &mut all);
    let mut found: Vec<(String, usize)> = all
        .iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            let name = path.strip_prefix(dir).unwrap().display().to_string();
            let times = count(&name, &text);
            (times > 0).then_some((name, times))
        })
        .collect();
    found.sort();
    found
}

/// A new way to reach `kubectl` fails here: use [`Kubectl`], or list it with its reason.
#[test]
fn kubectl_is_named_only_where_listed() {
    // (file, times `"kubectl"` appears, reason)
    const RUST: [(&str, usize, &str); 4] = [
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
        (
            "services/bounded.rs",
            2,
            "Kubectl::find, and the command shown to the user",
        ),
    ];
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = counted(&src, |name, text| {
        let rust = name.ends_with(".rs");
        if rust {
            code(text).matches("\"kubectl\"").count()
        } else {
            0
        }
    });
    let listed: Vec<_> = RUST.iter().map(|(f, n, _)| (f.to_string(), *n)).collect();
    assert_eq!(found, listed);
}

/// Every script and host program in the repository that runs `kubectl` is listed.
#[test]
fn scripts_run_only_the_listed_kubectl() {
    // (file, lines that run kubectl or name it as a program, reason). The app runs and waits
    // for render.sh and the air-gap download and install; the download runs none itself.
    const SCRIPTS: [(&str, usize, &str); 11] = [
        (
            "airgap/install_from_airgap.sh",
            1,
            "apply to the app's own VM (certificate login), requests bounded",
        ),
        (
            "airgap/verify_offline_images.sh",
            2,
            "make verify-airgap only",
        ),
        (
            "ci/check_manifests.py",
            2,
            "CI: a stand-in and local kustomize",
        ),
        ("e2e/03_kagent_fault_injection.py", 1, "make test-e2e only"),
        ("e2e/04_coding_agent_patch.py", 1, "make test-e2e only"),
        (
            "k8s/remote-reader/setup-remote-reader.sh",
            14,
            "run by hand",
        ),
        (
            "k8s/remote-reader/teardown-remote-reader.sh",
            9,
            "run by hand",
        ),
        (
            "k8s/render.sh",
            1,
            "kustomize of local files: no cluster, no login",
        ),
        ("k8s/repair-k3s-cred-port.sh", 1, "make cluster-repair only"),
        ("k8s/simulated-gpu.sh", 2, "make only"),
        ("rag/rag_host.py", 1, "a search keyword, not run"),
    ];
    let scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts");
    let found = counted(&scripts, |name, text| {
        if name.ends_with(".sh") {
            kubectl_runs(text).len()
        } else if name.ends_with(".py") {
            text.matches("\"kubectl\"").count()
        } else {
            0
        }
    });
    let listed: Vec<_> = SCRIPTS
        .iter()
        .map(|(f, n, _)| (f.to_string(), *n))
        .collect();
    assert_eq!(found, listed);
    // The one that changes a cluster while the app waits bounds its requests.
    let install = std::fs::read_to_string(scripts.join("airgap/install_from_airgap.sh")).unwrap();
    assert!(kubectl_runs(&install)
        .iter()
        .all(|line| line.contains("--request-timeout=120s")));
}

/// A run of `stand` with its own record of groups, once the stand-in is at [`HANG`].
async fn hanging(
    stand: &StandIn,
    groups: &std::sync::Arc<Groups>,
) -> (tokio::task::JoinHandle<Result<Output, RunError>>, u32, u32) {
    let command = external_command_at(&stand.0.join("kubectl"), None);
    let groups = groups.clone();
    let run = tokio::spawn(async move { run_in(&groups, command, None, HANG_LIMIT).await });
    let (kubectl, plugin) = eventually("the stand-in hangs", || {
        stand.pid("kubectl.pid").zip(stand.pid("plugin.pid"))
    })
    .await;
    (run, kubectl, plugin)
}

/// #412: quitting ends what a run has started, its login plugin included, within a short
/// grace even when both ignore SIGTERM.
#[tokio::test]
async fn quitting_ends_the_runs_under_way() {
    for script in [HANG.to_string(), format!("trap '' TERM\n{HANG}")] {
        let groups = std::sync::Arc::new(Groups::default());
        let stand = StandIn::new(&script);
        let (run, kubectl, plugin) = hanging(&stand, &groups).await;
        let _left = GroupKill(kubectl);
        let started = std::time::Instant::now();
        groups.end_all();
        // Far below a run's own limit; loose for a busy host.
        assert!(started.elapsed() < Duration::from_secs(10), "{script}");
        eventually("kubectl and its plugin end", || {
            (!pid_is_alive(plugin) && process_group_is_empty(kubectl)).then_some(())
        })
        .await;
        let ended = tokio::time::timeout(HANG_LIMIT, run).await.expect("run");
        assert!(!ended.expect("task").expect("output").status.success());
    }
}

/// SIGTERM comes first, so that a login plugin saving a rotated token can finish.
#[tokio::test]
async fn quitting_asks_before_it_kills() {
    let groups = std::sync::Arc::new(Groups::default());
    let stand = StandIn::new(&format!(
        "trap 'echo asked > \"$DIR/asked\"; exit' TERM\n{HANG}"
    ));
    let (run, kubectl, _) = hanging(&stand, &groups).await;
    let _left = GroupKill(kubectl);
    groups.end_all();
    assert_eq!(stand.file("asked"), "asked\n");
    let ended = tokio::time::timeout(HANG_LIMIT, run).await.expect("run");
    assert!(ended.expect("task").is_ok());
}

/// A run that starts as the app quits does not survive it either.
#[tokio::test]
async fn a_run_started_while_quitting_is_ended_at_once() {
    let groups = Groups::default();
    groups.end_all();
    let stand = StandIn::new("exec sleep 300");
    let command = external_command_at(&stand.0.join("kubectl"), None);
    let run = tokio::time::timeout(HANG_LIMIT, run_in(&groups, command, None, HANG_LIMIT));
    assert!(!run.await.expect("ended").expect("output").status.success());
}

/// What a command that ended by itself left running is not signalled: not once its run is
/// over, and not in the moment between the reap and the end of its record.
#[tokio::test]
async fn quitting_signals_nothing_that_was_reaped() {
    let leave = "sleep 300 >/dev/null 2>&1 &\necho $! > \"$DIR/plugin.pid\"";
    let groups = Groups::default();
    let stand = StandIn::new(leave);
    let command = external_command_at(&stand.0.join("kubectl"), None);
    let run = run_in(&groups, command, None, HANG_LIMIT).await;
    assert!(run.expect("output").status.success());
    assert!(groups.live().ids.is_empty(), "the record ends with the run");

    let reaped = StandIn::new(leave);
    let mut child = std::process::Command::new(reaped.0.join("kubectl"))
        .process_group(0)
        .spawn()
        .expect("spawn");
    let _left = GroupKill(child.id());
    child.wait().expect("wait");
    groups.add(child.id());
    groups.end_all();
    for plugin in [stand.pid("plugin.pid"), reaped.pid("plugin.pid")] {
        let plugin = plugin.expect("pid");
        assert!(pid_is_alive(plugin), "left alone");
        // SAFETY: the stand-in's own sleep, seen alive just above.
        unsafe { libc::kill(plugin as i32, libc::SIGKILL) };
    }
}

#[test]
fn the_app_ends_the_runs_when_it_exits() {
    let lib = include_str!("../../lib.rs");
    let exit = lib.split("tauri::RunEvent::Exit").nth(1).expect("exit arm");
    assert!(exit.contains("services::bounded::end_all();"));
}

/// #412: what a `colima` run writes is kept in files only this user can read.
#[test]
fn an_output_file_is_private_and_unnamed() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let file = output_file().unwrap();
    let data = file.metadata().unwrap();
    assert_eq!(data.permissions().mode() & 0o777, 0o600);
    assert_eq!(data.nlink(), 0);
}

/// `helm`, `colima` and `bash` are run where their limit is; `helm` only through [`Helm`].
#[test]
fn helm_colima_and_bash_are_named_only_where_listed() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let named = |what: &'static str| {
        counted(&src, move |name, text| {
            if name.ends_with(".rs") {
                code(text).matches(what).count()
            } else {
                0
            }
        })
    };
    let listed = |files: &[(&str, usize)]| {
        files
            .iter()
            .map(|(f, n)| (f.to_string(), *n))
            .collect::<Vec<_>>()
    };
    // Helm::find and with_recovery's commands, and the two status commands shown to the user.
    assert_eq!(
        named("\"helm\""),
        listed(&[
            ("commands/colima.rs", 1),
            ("commands/kagent.rs", 1),
            ("services/bounded.rs", 2),
        ])
    );
    // Its definition; `colima status` (get_cluster_status, and app_vm_down via prefect), start
    // and stop.
    assert_eq!(
        named("colima_command("),
        listed(&[
            ("commands/colima.rs", 3),
            ("commands/prefect.rs", 1),
            ("services/process.rs", 1),
        ])
    );
    // The command shown to the user and the word looked for in its stderr, and colima_command.
    assert_eq!(
        named("\"colima\""),
        listed(&[("commands/colima.rs", 2), ("services/process.rs", 2)])
    );
    // The air-gap scripts, and render.sh (local `kubectl kustomize`).
    assert_eq!(
        named("\"bash\""),
        listed(&[("commands/colima.rs", 1), ("commands/provision.rs", 1)])
    );
}

/// #412: the failure of a change that was no longer waited for is stored while what refuses the
/// next one is still held, so that the next one cannot clear it first.
#[tokio::test]
async fn a_late_failure_is_taken_before_the_hold_is_released() {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    struct Held(Arc<AtomicBool>);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let stand = StandIn::new("sleep 0.4\nexit 1");
    let held = Arc::new(AtomicBool::new(true));
    let (seen, told) = std::sync::mpsc::channel();
    let flag = held.clone();
    let waited = run_uncut(
        external_command_at(&stand.0.join("kubectl"), None),
        Duration::from_millis(50),
        Held(held.clone()),
        |_, _| {},
        move |_| seen.send(flag.load(Ordering::SeqCst)).unwrap(),
    )
    .await;
    assert!(matches!(waited, Err(RunError::TimedOut { .. })));
    let still_held = eventually("the late result", || told.try_recv().ok()).await;
    assert!(still_held, "released first");
}
