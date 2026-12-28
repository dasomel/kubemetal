//! #400: every kubectl here is a shell stand-in; no cluster or network beyond loopback.
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::commands::port_forward::target::tests::{reading, Stub};
use crate::commands::port_forward::target::{s3_upload, S3Remote};
use crate::services::process::{external_command, pid_is_alive};
use crate::test_wait::{eventually, HANG_LIMIT};

/// A directory with a `kubectl` that runs `script`; `$DIR` in it is that directory.
pub(crate) struct Kubectl(pub(crate) PathBuf);

impl Kubectl {
    pub(crate) fn new(script: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("km-secret-{}-{n}", std::process::id()));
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

    pub(crate) async fn read(&self, limit: Duration) -> Result<Vec<CredentialItem>, SecretError> {
        let program = self.0.join("kubectl");
        let read = read_with(&program, limit, "saved", "ns");
        tokio::time::timeout(HANG_LIMIT, read)
            .await
            .expect("the read never returned")
    }

    fn pid(&self, file: &str) -> Option<u32> {
        std::fs::read_to_string(self.0.join(file))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

impl Drop for Kubectl {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `seaweedfs-s3-credentials` as kubectl prints it: `id` / `key`.
const FOUND: &str = r#"echo '{"data":{"access-key-id":"aWQ=","secret-access-key":"a2V5"}}'"#;

fn says(stderr: &str) -> String {
    format!("cat >&2 <<'END'\n{stderr}\nEND\nexit 1")
}

/// What real kubectl 1.38 prints, measured against a stand-in API server.
const FAILURES: [(&str, &str); 7] = [
    ("not_found", "Error from server (NotFound): secrets \"seaweedfs-s3-credentials\" not found"),
    ("forbidden", "Error from server (Forbidden): secrets \"seaweedfs-s3-credentials\" is forbidden: User \"x\" cannot get resource \"secrets\""),
    ("unauthorized", "error: You must be logged in to the server (Unauthorized)"),
    ("unauthorized", "Unable to connect to the server: getting credentials: exec: executable /usr/bin/false failed with exit code 1"),
    ("timeout", "Unable to connect to the server: net/http: request canceled (Client.Timeout exceeded while awaiting headers)"),
    ("unreachable", "The connection to the server 127.0.0.1:1 was refused - did you specify the right host or port?"),
    // A 404 that says nothing about this Secret, e.g. a wrong API path behind a proxy.
    ("failed", "Error from server (NotFound): the server could not find the requested resource"),
];

const UNREADABLE: [&str; 4] = [
    "echo garbage",
    "echo '{}'",
    r#"echo '{"data":{"access-key-id":"aWQ="}}'"#,
    r#"echo '{"data":{"access-key-id":"aWQ=","secret-access-key":"!!"}}'"#,
];

#[tokio::test]
async fn each_failure_has_its_own_reason_and_success_gives_both_keys() {
    let found = Kubectl::new(FOUND).read(HANG_LIMIT).await.unwrap();
    let found: Vec<_> = found.iter().map(|c| (&*c.key, &*c.value)).collect();
    assert_eq!(
        found,
        [("access-key-id", "id"), ("secret-access-key", "key")]
    );
    for (code, stderr) in FAILURES {
        let error = Kubectl::new(&says(stderr)).read(HANG_LIMIT).await;
        let error = error.expect_err(code);
        assert_eq!(error.code, code, "{stderr}");
        assert_eq!(error.saved, "saved/ns");
    }
    for script in UNREADABLE {
        let error = Kubectl::new(script).read(HANG_LIMIT).await;
        assert_eq!(error.expect_err(script).code, "unreadable", "{script}");
    }
}

/// The request names the saved target, bounds itself and cannot wait for input.
#[tokio::test]
async fn kubectl_gets_a_request_limit_and_no_input() {
    let kubectl = Kubectl::new(&format!(
        "echo \"$@\" > \"$DIR/args\"\ncat > \"$DIR/stdin\"\n{FOUND}"
    ));
    kubectl.read(HANG_LIMIT).await.unwrap();
    let args = std::fs::read_to_string(kubectl.0.join("args")).unwrap();
    assert_eq!(
        args.trim(),
        "--context saved --request-timeout=15s get secret seaweedfs-s3-credentials -n ns -o json"
    );
    assert_eq!(std::fs::read(kubectl.0.join("stdin")).unwrap(), b"");
}

/// A login plugin that waits for input: kubectl's own limit does not end it, ours does, and
/// neither kubectl nor the plugin is left.
#[tokio::test]
async fn a_hanging_read_ends_at_the_limit_and_leaves_no_process() {
    let kubectl = Kubectl::new(
        "echo $$ > \"$DIR/kubectl.pid\"\nsleep 300 &\necho $! > \"$DIR/plugin.pid\"\nwait",
    );
    // A busy host may not have started the plugin within the first limit: try a longer one.
    let mut limit = Duration::from_millis(500);
    let (error, parent, plugin) = loop {
        let error = kubectl.read(limit).await.expect_err("a hang is an error");
        if let (Some(parent), Some(plugin)) =
            (kubectl.pid("kubectl.pid"), kubectl.pid("plugin.pid"))
        {
            break (error, parent, plugin);
        }
        limit *= 2;
        assert!(limit < HANG_LIMIT);
    };
    assert_eq!(error.code, "timeout");
    assert!(!pid_is_alive(parent), "kubectl is reaped before returning");
    eventually("the login plugin ends", || {
        (!pid_is_alive(plugin)).then_some(())
    })
    .await;
}

/// A backup upload whose credentials `kubectl` provides, to a stand-in S3.
async fn upload(script: &str, limit: Duration) -> (Result<String, String>, Vec<String>, String) {
    let kubectl = Kubectl::new(script);
    let stub = Stub::start();
    let used = std::sync::Mutex::new(String::new());
    let outcome = s3_upload(
        || async { Ok(reading(&[("seaweedfs-s3", "saved", stub.port)])) },
        |_, _| kubectl.read(limit),
        |remote: S3Remote| {
            *used.lock().unwrap() = format!("{}:{}", remote.access_key, remote.secret_key);
            async move {
                let sent = external_command("curl")?
                    .args(["-sf", "-X", "PUT", &format!("{}/dvc", remote.url)])
                    .output()
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(sent.status.success());
                Ok("done".to_string())
            }
        },
    )
    .await;
    let requests = stub.requests();
    (outcome, requests, used.into_inner().unwrap())
}

#[tokio::test]
async fn a_backup_sends_nothing_unless_the_secret_was_read_or_does_not_exist() {
    let failures = FAILURES.iter().filter(|(code, _)| *code != "not_found");
    let scripts = failures
        .map(|(code, stderr)| (*code, says(stderr)))
        .chain(UNREADABLE.map(|script| ("unreadable", script.to_string())))
        .chain([("timeout", "exec sleep 300".to_string())]);
    for (code, script) in scripts {
        let limit = if script.contains("sleep") {
            Duration::from_millis(200)
        } else {
            HANG_LIMIT
        };
        let (outcome, requests, _) = upload(&script, limit).await;
        let error = outcome.expect_err(&script);
        let body = error.strip_prefix("secret_unread:").expect(&error);
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["code"], code, "{script}");
        assert_eq!(body["backup"], true);
        assert!(requests.is_empty(), "{script}: {requests:?}");
    }
    // The two outcomes that send: the Secret's keys, and the manifest's when there is none.
    for (script, keys) in [
        (FOUND.to_string(), "id:key"),
        (says(FAILURES[0].1), "kubemetal:kubemetal-local"),
    ] {
        let (outcome, requests, used) = upload(&script, HANG_LIMIT).await;
        assert_eq!(outcome, Ok("done".into()));
        assert_eq!(requests, ["PUT /dvc"]);
        assert_eq!(used, keys);
    }
}

/// Stderr as kubectl prints it, the code and the one line kept as detail. Help, HTML and retry
/// lines surround the error that says what happened.
const MULTILINE: [(&str, &str, &str); 6] = [
    (
        "unauthorized",
        "E1228 13:00:00.1 1 memcache.go:381] \"Unhandled Error\" err=\"refused\"\nUnable to connect to the server: getting credentials: exec: executable nope not found\n\nIt looks like you are trying to use a client-go credential plugin that is not installed.\n\nTo learn more about this feature, consult the documentation available at:\n      https://kubernetes.io/docs/reference/access-authn-authz/authentication/#client-go-credential-plugins",
        // The redactor takes `credentials:` for a key and hides the word after it.
        "Unable to connect to the server: getting credentials: [REDACTED] executable nope not found",
    ),
    (
        "forbidden",
        "Error from server (Forbidden): <html>\n<head><title>403 Forbidden</title></head>\n</html> (get secrets seaweedfs-s3-credentials)",
        "Error from server (Forbidden): <html>",
    ),
    (
        "timeout",
        "E1228 13:16:24.9 1 request.go:1205] \"Unexpected error\"\nerror: unexpected error when reading response body. Please retry. Original error: net/http: request canceled (Client.Timeout or context cancellation while reading body)",
        "error: unexpected error when reading response body. Please retry. Original error: net/http: request canceled (Client.Timeout or context cancellation while reading body)",
    ),
    (
        "timeout",
        "error: unexpected error when reading response body. Please retry. Original error: context deadline exceeded",
        "error: unexpected error when reading response body. Please retry. Original error: context deadline exceeded",
    ),
    // Only the exact answer as the very last line allows a backup to continue.
    (
        "failed",
        "Error from server (NotFound): secrets \"seaweedfs-s3-credentials\" not found\nplease",
        "Error from server (NotFound): secrets \"seaweedfs-s3-credentials\" not found",
    ),
    (
        "unreachable",
        "Error from server (NotFound): secrets \"seaweedfs-s3-credentials\" not found\nThe connection to the server h was refused\nplease",
        "The connection to the server h was refused",
    ),
];

#[tokio::test]
async fn the_line_that_says_what_happened_is_classified_and_kept() {
    for (code, stderr, detail) in MULTILINE {
        let error = Kubectl::new(&says(stderr)).read(HANG_LIMIT).await;
        let error = error.expect_err(stderr);
        assert_eq!((error.code, &*error.detail), (code, detail), "{stderr}");
    }
}

/// Every part of a password is gone, however it is written and whatever surrounds it, and the
/// failure stays readable.
#[test]
fn no_part_of_a_password_is_shown() {
    let separators = [
        " ", "\"", "\\\"", "@", "/", "://", "%40", "?", "#", "'", ": ", "\u{a0}", "\u{3000}",
        "한글",
    ];
    // What stands right before and after the URL.
    let around = [
        (" ", " "),
        ("\u{a0}", "\u{a0}refused"),
        ("\u{3000}", "\u{3000}refused"),
        (" 프록시\u{3000}", " 거부"),
        (" 접속\u{a0}\"", "\" 실패"),
    ];
    for separator in separators {
        for scheme in ["http://", ""] {
            for times in [1, 2] {
                for (before, after) in around {
                    let url = format!("{scheme}alice:Zq1{separator}Zq2@proxy.corp:3128");
                    let urls = vec![url; times].join(" then ");
                    let start = format!("Unable to connect to the server: proxyconnect{before}");
                    let stderr = format!("{start}{urls}{after}.");
                    let (code, detail) = failure(&stderr);
                    assert_eq!(code, "unreachable", "{stderr}");
                    for part in ["Zq1", "Zq2", "alice"] {
                        assert!(!detail.contains(part), "{stderr} -> {detail}");
                    }
                    assert!(detail.starts_with(&start), "{stderr} -> {detail}");
                    let end = format!("@proxy.corp:3128{after}.");
                    assert!(detail.ends_with(&end), "{stderr} -> {detail}");
                }
            }
        }
    }
    for stderr in [
        "error: sent Authorization: Bearer Zq1.Zq2-token",
        "error: exec plugin printed token=Zq1Zq2",
        // The redactor alone would remove the `@` and leave what comes before it.
        "error: Get \"http://alice:Zq1 token=Zq2@proxy\"",
    ] {
        let detail = failure(stderr).1;
        assert!(
            !detail.contains("Zq1") && !detail.contains("Zq2"),
            "{detail}"
        );
    }
}

/// Arbitrary mixes of what the masking looks for and of multi-byte text: it never panics, and
/// a password between `name:` and `@` never comes out.
#[test]
fn mixed_input_neither_panics_nor_leaks() {
    const PIECES: [&str; 16] = [
        "\u{a0}", "\u{3000}", ":", "@", "\"", "://", "한", "é", "🙂", " ", "\\", "/", "'", "%",
        "=", "a",
    ];
    // A fixed linear congruential generator: the same inputs on every run.
    let mut seed: u64 = 400;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as usize % below
    };
    let mut mix = || {
        (0..next(9))
            .map(|_| PIECES[next(PIECES.len())])
            .collect::<String>()
    };
    for round in 0..20_000 {
        let scheme = if round % 2 == 0 { "http://" } else { "" };
        let line = format!("error: {}{scheme}alice:Zq1{}Zq2@{}", mix(), mix(), mix());
        let detail = failure(&line).1;
        assert!(
            !detail.contains("Zq1") && !detail.contains("Zq2"),
            "{line:?} -> {detail:?}"
        );
        // Nothing in particular is expected of these but that they come back.
        failure(&format!("{}{}{}", mix(), mix(), mix()));
    }
}

#[test]
fn known_failures_keep_what_says_what_happened() {
    for (line, kept) in [
        (FAILURES[0].1, &["(NotFound)", "seaweedfs-s3-credentials", "not found"][..]),
        (FAILURES[1].1, &["(Forbidden)", "secrets \"seaweedfs-s3-credentials\" is forbidden", "cannot get resource \"secrets\""]),
        (
            "Error from server (Forbidden): secrets \"seaweedfs-s3-credentials\" is forbidden: User \"name@example.com\" cannot get resource \"secrets\"",
            &["(Forbidden)", "secrets \"seaweedfs-s3-credentials\" is forbidden", "cannot get resource \"secrets\""],
        ),
        (FAILURES[2].1, &["You must be logged in to the server (Unauthorized)"]),
        (MULTILINE[0].1, &["getting credentials:", "executable nope not found"]),
        (FAILURES[4].1, &["Client.Timeout exceeded while awaiting headers"]),
        (FAILURES[5].1, &["server 127.0.0.1:1 was refused"]),
        (FAILURES[6].1, &["the server could not find the requested resource"]),
        (
            "Unable to connect to the server: dial tcp 10.0.0.7:6443: i/o timeout",
            &["dial tcp 10.0.0.7:6443: i/o timeout"],
        ),
        (
            "error: context \"admin@kubernetes\" does not exist",
            &["context \"admin@kubernetes\" does not exist"],
        ),
    ] {
        let detail = failure(line).1;
        for part in kept {
            assert!(detail.contains(part), "{line} -> {detail}");
        }
    }
}

#[test]
fn the_detail_is_redacted_before_it_is_cut() {
    let stderr = format!(
        "error: {} http://alice:{}@proxy:1",
        "x".repeat(270),
        "S".repeat(100)
    );
    let detail = failure(&stderr).1;
    assert!(detail.chars().count() <= 300, "{detail}");
    assert!(
        !detail.contains("alice") && !detail.contains("SSS"),
        "{detail}"
    );
    assert!(detail.contains("http://[REDACTED]@"), "{detail}");
}

/// Starts `script` and waits for its `plugin.pid`, retrying with a longer limit on a busy host.
async fn read_until_started(script: &str) -> (Kubectl, SecretError, u32) {
    let kubectl = Kubectl::new(script);
    let mut limit = Duration::from_millis(500);
    loop {
        let error = kubectl.read(limit).await.expect_err("a hang is an error");
        if let Some(plugin) = kubectl.pid("plugin.pid") {
            return (kubectl, error, plugin);
        }
        limit *= 2;
        assert!(limit < HANG_LIMIT);
    }
}

/// A plugin that is saving a rotated token is told to stop and given time to finish.
#[tokio::test]
async fn at_the_limit_the_group_is_asked_to_stop_first() {
    let (kubectl, error, plugin) = read_until_started(
        "sh -c 'trap \"sleep 0.2; : > \\\"$0/saved\\\"; exit\" TERM; echo $$ > \"$0/plugin.pid\"; while :; do sleep 0.05; done' \"$DIR\" &\nwait",
    )
    .await;
    assert_eq!(error.code, "timeout");
    assert!(kubectl.0.join("saved").exists(), "killed while saving");
    eventually("the plugin ends", || (!pid_is_alive(plugin)).then_some(())).await;
}

#[tokio::test]
async fn a_plugin_that_ignores_the_request_to_stop_is_killed() {
    let (_kubectl, _, plugin) = read_until_started(
        "sh -c 'trap \"\" TERM; echo $$ > \"$0/plugin.pid\"; exec sleep 300' \"$DIR\" &\nwait",
    )
    .await;
    eventually("the plugin ends", || (!pid_is_alive(plugin)).then_some(())).await;
}

/// The command can be dropped before the limit; nothing of it may stay.
#[tokio::test]
async fn a_dropped_read_leaves_no_process() {
    let kubectl = Kubectl::new("sleep 300 &\necho $! > \"$DIR/plugin.pid\"\nwait");
    let plugin = tokio::select! {
        _ = kubectl.read(HANG_LIMIT) => panic!("the read ended"),
        plugin = eventually("the plugin starts", || kubectl.pid("plugin.pid")) => plugin,
    };
    eventually("the plugin ends", || (!pid_is_alive(plugin)).then_some(())).await;
}

/// A process a login plugin leaves behind holds the pipes: it does not turn a finished read
/// into a failure, and it is not ended.
#[tokio::test]
async fn a_process_left_holding_the_pipes_changes_nothing() {
    // It waits for `go`, then shows that it is still there.
    let left = "(while [ -d \"$DIR\" ] && [ ! -f \"$DIR/go\" ]; do sleep 0.05; done; : > \"$DIR/alive\") &";
    for (answer, code) in [
        (FOUND.to_string(), None),
        (
            "printf '{\"data\":{\"access-key-id\":'".to_string(),
            Some("unreadable"),
        ),
        (says(FAILURES[1].1), Some("forbidden")),
    ] {
        let kubectl = Kubectl::new(&format!("{left}\n{answer}"));
        let read = kubectl.read(HANG_LIMIT).await;
        assert_eq!(read.as_ref().err().map(|e| e.code), code, "{answer}");
        std::fs::write(kubectl.0.join("go"), "").unwrap();
        eventually("the process left behind goes on", || {
            kubectl.0.join("alive").exists().then_some(())
        })
        .await;
    }
}
