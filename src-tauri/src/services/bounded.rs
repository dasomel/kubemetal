//! #403 (D72): how the app runs a command it waits for. [`run`] always ends: the whole run,
//! login plugin included, has a limit, and at the limit its process group is stopped and reaped.
//! `--request-timeout` does not do that (measured with kubectl 1.38: a hanging login plugin was
//! still running at 40 s with 3 s). [`run_uncut`] is for a command that must not be stopped.
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::services::process::{
    child_state, external_command_at, process_group_is_empty, resolve_cli_path, ChildState,
};
use crate::services::support_bundle::redact_text;

// kubectl asks for the server's API list first and tries five times before it gives up
// (measured, kubectl 1.38: 15 s with `--request-timeout=3s`), so an unanswered server is
// reported by kubectl only after five request timeouts. These limits are on the whole run.

/// A read of one object or list that a screen waits for: short. A token refresh (seconds) and a
/// few round trips over a slow VPN fit well inside.
pub(crate) const READ_LIMIT: Duration = Duration::from_secs(20);
/// A read whose requests carry `--request-timeout=30s`: above one such request, so that a slow
/// one that is answered is kept. Silence would end in kubectl after about 150 s; this is first.
pub(crate) const REQUEST_READ_LIMIT: Duration = Duration::from_secs(45);
/// `apply` and `delete`. An apply's requests are allowed 120 s each: five tries for the API list
/// take up to 600 s when only the last is answered, and the objects follow, so 300 s more. A
/// delete also waits for finalizers. Cutting a write leaves its outcome unknown.
pub(crate) const WRITE_LIMIT: Duration = Duration::from_secs(900);
/// The bridge probe: kubectl waits up to 1 min for the pod to run (`--pod-running-timeout`),
/// a request is allowed 120 s and `curl` 10 s. A cluster slower than this leaves the address
/// unknown, which the user can detect again.
pub(crate) const PROBE_LIMIT: Duration = Duration::from_secs(300);

/// #412: `helm upgrade`. Its own `--timeout` (5 min by default) is per wait, so a chart with
/// hooks before and after can take 10 min and be healthy; the chart pull comes on top.
pub(crate) const HELM_LIMIT: Duration = Duration::from_secs(900);
/// #412: the air-gap install loads some GB of images, runs `helm` twice and applies the stack.
pub(crate) const AIRGAP_INSTALL_LIMIT: Duration = Duration::from_secs(3600);
/// #412: the air-gap download fetches some GB: 6 h needs about 46 KB/s per GB, so 250 KB/s is
/// enough for about 5.4 GB in all.
pub(crate) const AIRGAP_DOWNLOAD_LIMIT: Duration = Duration::from_secs(6 * 3600);
/// #412: how long `colima start` and `stop` are waited for before the screen is told that
/// there is no answer yet. Nothing is stopped then. A first start downloads a VM image and k3s.
pub(crate) const COLIMA_START_WAIT: Duration = Duration::from_secs(900);
pub(crate) const COLIMA_STOP_WAIT: Duration = Duration::from_secs(300);

/// What a process group past its limit gets between SIGTERM and SIGKILL, so that a login plugin
/// saving a rotated token can finish.
const TERM_GRACE: Duration = Duration::from_secs(1);
/// How long the pipes are still read once the command has ended and something else holds them.
const PIPE_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) enum RunError {
    /// Did not end within `limit`. `stdout` is what it had written by then.
    TimedOut { limit: Duration, stdout: Vec<u8> },
    /// Could not be started or its pipes not read.
    Io(std::io::Error),
}

/// What the groups get between SIGTERM and SIGKILL when the app quits: the quit waits for it.
const QUIT_GRACE: Duration = Duration::from_millis(500);

/// #412: the process groups of the runs under way, so that quitting the app can end them: a
/// run's limit dies with the app. A crash or SIGKILL of the app still leaves them.
#[derive(Default)]
pub(crate) struct Groups(Mutex<Live>);

#[derive(Default)]
struct Live {
    ids: HashSet<u32>,
    /// The app is quitting: a group that starts now is ended at once.
    closed: bool,
}

static LIVE: std::sync::LazyLock<Groups> = std::sync::LazyLock::new(Groups::default);

/// For the app's exit (`RunEvent::Exit`). An `apply` or `delete` ended here leaves its outcome
/// unknown, as one cut at its limit does (D72); nobody is left to be told.
pub(crate) fn end_all() {
    LIVE.end_all();
}

impl Groups {
    fn live(&self) -> MutexGuard<'_, Live> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, pid: u32) {
        let mut live = self.live();
        if live.closed {
            signal_group(pid, libc::SIGKILL);
        } else {
            live.ids.insert(pid);
        }
    }

    fn remove(&self, pid: u32) {
        self.live().ids.remove(&pid);
    }

    /// SIGTERM to every group whose command is not reaped, SIGKILL for what is still there
    /// after `QUIT_GRACE`. Blocks; the lock is held, so no run starts or ends its record.
    pub(crate) fn end_all(&self) {
        let mut live = self.live();
        live.closed = true;
        // A reaped command ended by itself; what it left running is not ours to end.
        let held: Vec<u32> = live
            .ids
            .drain()
            .filter(|pid| !matches!(child_state(*pid), ChildState::NotOurs))
            .collect();
        held.iter()
            .for_each(|pid| signal_group(*pid, libc::SIGTERM));
        let until = std::time::Instant::now() + QUIT_GRACE;
        let left = |pid: &u32| !process_group_is_empty(*pid);
        while held.iter().any(left) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        for pid in held.into_iter().filter(left) {
            signal_group(pid, libc::SIGKILL);
        }
    }
}

fn signal_group(pid: u32, signal: i32) {
    if pid > 1 && pid <= i32::MAX as u32 {
        // SAFETY: plain syscall; `process_group(0)` made this child the group's leader.
        unsafe { libc::killpg(pid as i32, signal) };
    }
}

/// The process group of a command that has not ended by itself, so that a login plugin it
/// started does not outlive it; `kill_on_drop` only reaches the command. It is signalled only
/// while the command is not reaped, which keeps the group id its own.
struct Group<'a>(Option<u32>, &'a Groups);

impl<'a> Group<'a> {
    fn new(pid: Option<u32>, groups: &'a Groups) -> Self {
        if let Some(pid) = pid {
            groups.add(pid);
        }
        Self(pid, groups)
    }

    fn signal(&self, signal: i32) {
        if let Some(pid) = self.0 {
            signal_group(pid, signal);
        }
    }

    /// The command is reaped, or nothing of the group is left to signal.
    fn release(&mut self) {
        if let Some(pid) = self.0.take() {
            self.1.remove(pid);
        }
    }

    /// SIGTERM, then SIGKILL for what is still there after `TERM_GRACE`.
    async fn end(&mut self) {
        let Some(pid) = self.0 else { return };
        self.signal(libc::SIGTERM);
        let until = tokio::time::Instant::now() + TERM_GRACE;
        while !process_group_is_empty(pid) && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !process_group_is_empty(pid) {
            self.signal(libc::SIGKILL);
        }
        self.release();
    }
}

impl Drop for Group<'_> {
    fn drop(&mut self) {
        // The run was abandoned: nothing waits, so nothing is given time.
        self.signal(libc::SIGKILL);
        self.release();
    }
}

async fn read_into(
    pipe: Option<impl AsyncRead + Unpin>,
    bytes: &mut Vec<u8>,
) -> std::io::Result<()> {
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(bytes).await?;
    }
    Ok(())
}

/// Runs `command` in its own process group and returns what it said, within `limit`. Its stdin
/// is `input`, then closed; without `input` there is none.
pub(crate) async fn run(
    command: Command,
    input: Option<&[u8]>,
    limit: Duration,
) -> Result<Output, RunError> {
    run_in(&LIVE, command, input, limit).await
}

async fn run_in(
    groups: &Groups,
    mut command: Command,
    input: Option<&[u8]>,
    limit: Duration,
) -> Result<Output, RunError> {
    let mut child = command
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(RunError::Io)?;
    let mut group = Group::new(child.id(), groups);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (to, out, err) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut pipes = Box::pin(async {
        let write = async {
            match (to, input) {
                (Some(mut to), Some(input)) => to.write_all(input).await,
                _ => Ok(()),
            }
        };
        let (written, a, b) = tokio::join!(
            write,
            read_into(out, &mut stdout),
            read_into(err, &mut stderr)
        );
        (written, a.and(b))
    });
    let mut piped = None;
    let waited = tokio::time::timeout(limit, async {
        loop {
            tokio::select! {
                status = child.wait() => break status,
                done = &mut pipes, if piped.is_none() => piped = Some(done),
            }
        }
    })
    .await;
    let Ok(status) = waited else {
        // The pipes stay open meanwhile: a plugin that writes as it stops is not cut off.
        group.end().await;
        let _ = child.wait().await;
        if piped.is_none() {
            let _ = tokio::time::timeout(PIPE_GRACE, &mut pipes).await;
        }
        drop(pipes);
        return Err(RunError::TimedOut { limit, stdout });
    };
    // It ended by itself: what a plugin deliberately left running is not ours to end.
    group.release();
    if piped.is_none() {
        // Something else may hold the pipes for good; what the command wrote is there by now.
        piped = tokio::time::timeout(PIPE_GRACE, &mut pipes).await.ok();
    }
    drop(pipes);
    let status = status.map_err(RunError::Io)?;
    if let Some((written, read)) = piped {
        read.map_err(RunError::Io)?;
        // A command that failed says why itself; one that "succeeded" on part of its input
        // did not do what was asked.
        if status.success() {
            written.map_err(RunError::Io)?;
        }
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// A file for a command's output that has no name any more.
fn output_file() -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("kubemetal-run-{}-{n}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

fn whole(mut file: std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// #412: runs a command that must not be stopped, a `colima start` or `stop`, since a VM left
/// halfway is worse than a late answer. It is waited for `limit`; then [`RunError::TimedOut`]
/// means only that it has not answered: it runs on, `hold` is kept until it ends (`started` gets it
/// with the spawned pid), and `late`
/// gets what it ended with while `hold` is still kept. It is not recorded in [`Groups`], so
/// quitting the app leaves it running, and it writes to files, as a write into a pipe nobody
/// reads any more would end it.
pub(crate) async fn run_uncut<H: Send + 'static>(
    mut command: Command,
    limit: Duration,
    hold: H,
    started: impl FnOnce(&H, u32),
    late: impl FnOnce(std::io::Result<Output>) + Send + 'static,
) -> Result<Output, RunError> {
    let (out, err) = (|| Ok((output_file()?, output_file()?)))().map_err(RunError::Io)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(RunError::Io)?)
        .stderr(err.try_clone().map_err(RunError::Io)?)
        .process_group(0)
        .spawn()
        .map_err(RunError::Io)?;
    if let Some(pid) = child.id() {
        started(&hold, pid);
    }
    let mut ran = tokio::spawn(async move {
        let status = child.wait().await;
        let output = (|| {
            Ok(Output {
                status: status?,
                stdout: whole(out)?,
                stderr: whole(err)?,
            })
        })();
        (output, hold)
    });
    // Dropping the handle leaves the task, and with it the command and `hold`.
    match tokio::time::timeout(limit, &mut ran).await {
        Ok(joined) => {
            let (output, _hold) = joined
                .map_err(std::io::Error::other)
                .map_err(RunError::Io)?;
            output.map_err(RunError::Io)
        }
        Err(_) => {
            tokio::spawn(async move {
                if let Ok((output, hold)) = ran.await {
                    late(output);
                    drop(hold);
                }
            });
            Err(RunError::TimedOut {
                limit,
                stdout: Vec::new(),
            })
        }
    }
}

/// The `kubectl` to run. Its path is private, so that it can only be run through [`run`].
pub(crate) struct Kubectl(PathBuf);

impl Kubectl {
    pub(crate) fn find() -> Result<Self, String> {
        resolve_cli_path("kubectl").map(Self)
    }

    /// A stand-in program.
    #[cfg(test)]
    pub(crate) fn at(program: impl Into<PathBuf>) -> Self {
        Self(program.into())
    }

    pub(crate) async fn run(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        input: Option<&[u8]>,
        limit: Duration,
    ) -> Result<Output, RunError> {
        let mut command = external_command_at(&self.0, None);
        command.args(args);
        run(command, input, limit).await
    }
}

/// The `helm` to run. As [`Kubectl`]: its path is private, so it can only be run through here.
pub(crate) struct Helm(PathBuf);

impl Helm {
    pub(crate) fn find() -> Result<Self, String> {
        resolve_cli_path("helm").map(Self)
    }

    /// A stand-in program.
    #[cfg(test)]
    pub(crate) fn at(program: impl Into<PathBuf>) -> Self {
        Self(program.into())
    }

    pub(crate) async fn run(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        limit: Duration,
    ) -> Result<Output, RunError> {
        let mut command = external_command_at(&self.0, None);
        command.args(args);
        run(command, None, limit).await
    }
}

/// External text as it may be shown: the support bundle's redactor (addresses, tokens, home
/// path).
pub(crate) fn redacted(text: &str) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    redact_text(text, home.as_deref())
}

/// The line of `kubectl`'s stderr that states what happened: the last one that starts like an
/// error, else the last one. Retry, help and HTML lines surround it.
pub(crate) fn error_line(stderr: &str) -> &str {
    let lines = || {
        stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let states_error = [
        "Unable to connect to the server",
        "The connection to the server",
        "Error from server",
        "error:",
    ];
    lines()
        .rfind(|line| states_error.iter().any(|start| line.starts_with(start)))
        .or_else(|| lines().next_back())
        .unwrap_or_default()
}

/// [`error_line`] as it may be shown: redacted, then cut.
pub(crate) fn shown_error(stderr: &str) -> String {
    redacted(error_line(stderr)).chars().take(300).collect()
}

/// How much of a failed write's stderr is shown, and how much of that is its start.
const ERROR_CHARS: usize = 2000;
const ERROR_HEAD_CHARS: usize = 1200;
const ERROR_TAIL_CHARS: usize = 700;
/// How far from a cut a line break is looked for, so that no line is shown half.
const LINE_NEAR_CUT: usize = 300;

/// A log line of client-go, as its retries print: `E1229 01:38:12.4 90157 memcache.go:381] …`.
fn is_log_line(line: &str) -> bool {
    let start = line.as_bytes();
    start.len() > 5
        && start[0] == b'E'
        && start[1..5].iter().all(u8::is_ascii_digit)
        && start[5] == b' '
        && line.split_once("] ").is_some_and(|(head, _)| {
            head.rsplit_once(".go:")
                .is_some_and(|(_, at)| at.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Why a write failed, as it may be shown: all of stderr, since admission denials, several
/// objects and field errors take several lines. Without client-go's log lines (unless there is
/// nothing else), blank runs as one, redacted; past `ERROR_CHARS` the start and the end stay.
pub(crate) fn full_error(stderr: &str) -> String {
    let logs_only = stderr
        .lines()
        .all(|line| line.trim().is_empty() || is_log_line(line));
    let mut kept: Vec<&str> = Vec::new();
    for line in stderr
        .lines()
        .filter(|line| logs_only || !is_log_line(line))
    {
        let blank = line.trim().is_empty();
        if !(blank && kept.last().is_none_or(|last| last.is_empty())) {
            kept.push(if blank { "" } else { line });
        }
    }
    let text = redacted(kept.join("\n").trim_end());
    let chars = text.chars().count();
    if chars <= ERROR_CHARS {
        return text;
    }
    let mut head: String = text.chars().take(ERROR_HEAD_CHARS).collect();
    if let Some(end) = head.rfind('\n') {
        if head[end..].chars().count() <= LINE_NEAR_CUT {
            head.truncate(end);
        }
    }
    let mut tail: String = text.chars().skip(chars - ERROR_TAIL_CHARS).collect();
    if let Some(end) = tail.find('\n') {
        if tail[..end].chars().count() < LINE_NEAR_CUT {
            tail.drain(..=end);
        }
    }
    let left_out = chars - head.chars().count() - tail.chars().count();
    format!("{head}\n… [{left_out} characters left out] …\n{tail}")
}

/// A command for the user to paste into a shell, every argument that needs it in POSIX single
/// quotes.
pub(crate) fn shell_command(program: &str, args: &[&str]) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:=,@%+".contains(c);
    let words = args.iter().map(|arg| {
        if !arg.is_empty() && arg.chars().all(plain) {
            arg.to_string()
        } else {
            format!("'{}'", arg.replace('\'', r"'\''"))
        }
    });
    std::iter::once(program.to_string())
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`shell_command`] of `kubectl`.
pub(crate) fn check_command(args: &[&str]) -> String {
    shell_command("kubectl", args)
}

/// What a command that did not end in time was doing. It decides the sentence the user reads.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Op {
    Read,
    /// The kubeconfig's context list: no cluster is asked.
    Contexts,
    Apply,
    Delete,
    Probe,
    ColimaStatus,
    /// Not stopped: it has only not answered yet ([`run_uncut`]).
    ColimaStart,
    /// As `ColimaStart`.
    ColimaStop,
    Helm,
    AirgapDownload,
    AirgapInstall,
}

const TIMEOUT_PREFIX: &str = "kubectl_timeout:";

pub(crate) fn is_timeout(error: &str) -> bool {
    error.starts_with(TIMEOUT_PREFIX)
}

/// The error a screen gets for a run that was cut, as a stable code the frontend translates
/// (D31). `target` is what was asked, `check` the command that shows how things are now. After
/// a write the outcome is unknown; `reported` is what it had printed until then. The code keeps
/// the name it had when only kubectl ran this way.
pub(crate) fn timeout_error(
    op: Op,
    target: &str,
    limit: Duration,
    check: &str,
    stdout: &[u8],
) -> String {
    let reported = match op {
        Op::Apply | Op::Delete | Op::Helm => {
            let said = redacted(&String::from_utf8_lossy(stdout));
            let said: Vec<&str> = said.lines().filter(|l| !l.trim().is_empty()).collect();
            said.join("; ").chars().take(600).collect()
        }
        // A script says where it is, so the last line is the one that counts.
        Op::AirgapDownload | Op::AirgapInstall => {
            let said = redacted(&String::from_utf8_lossy(stdout));
            let last = said.lines().rfind(|l| !l.trim().is_empty());
            last.unwrap_or_default().chars().take(600).collect()
        }
        Op::Read
        | Op::Contexts
        | Op::Probe
        | Op::ColimaStatus
        | Op::ColimaStart
        | Op::ColimaStop => String::new(),
    };
    let body = serde_json::json!({
        "op": op,
        "target": target,
        "seconds": limit.as_secs(),
        "check": check,
        "reported": reported,
    });
    format!("{TIMEOUT_PREFIX}{body}")
}

/// #412: a cut `helm` run may have left `release` pending. Puts into its code the commands that
/// clear it, each with the namespace and context it ran against, and for the air-gap install the
/// one that shows the applied stack. Any other error is returned as it came.
pub(crate) fn with_recovery(
    error: String,
    release: &str,
    namespace: &str,
    context: &str,
) -> String {
    let body = error.strip_prefix(TIMEOUT_PREFIX);
    let Some(Ok(mut body)) = body.map(serde_json::from_str::<serde_json::Value>) else {
        return error;
    };
    for verb in ["uninstall", "rollback"] {
        let args = [verb, release, "-n", namespace, "--kube-context", context];
        body[verb] = shell_command("helm", &args).into();
    }
    body["stack"] = check_command(&["--context", context, "get", "deploy", "-A"]).into();
    format!("{TIMEOUT_PREFIX}{body}")
}

/// [`RunError`] as the command's error string; `io` names what could not be run.
pub(crate) fn run_error(error: RunError, io: &str, op: Op, target: &str, check: &str) -> String {
    match error {
        RunError::TimedOut { limit, stdout } => timeout_error(op, target, limit, check, &stdout),
        RunError::Io(e) => format!("{io}: {e}"),
    }
}

#[cfg(test)]
pub(crate) mod tests;
