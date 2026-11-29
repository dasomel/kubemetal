//! CuMetal guided setup — D58.
//!
//! The D50 probe stays read-only. This module adds the only path in the app that installs
//! anything for CuMetal, and only when the user presses a button:
//!
//! 1. **Xcode** — never installed by the app. We detect `/Applications/Xcode.app` /
//!    `Xcode-beta.app` (preferring the selected developer dir when it is an Xcode) and, when it is
//!    missing, open the fixed Mac App Store page. When it is present we run the read-only
//!    `xcodebuild -checkFirstLaunchStatus`; a nonzero exit means "open Xcode once" (license /
//!    first-launch tasks are accepted in the GUI — `xcodebuild -license accept` needs sudo).
//! 2. **Metal Toolchain** — `xcodebuild -downloadComponent MetalToolchain`.
//! 3. **CuMetal CLI** — `brew tap lulzx/tap`, `brew trust --formula lulzx/tap/cumetal`,
//!    `brew install lulzx/tap/cumetal`. The trust scope is that one formula.
//!
//! Every argv is a compile-time constant ([`plan`]); the frontend picks a [`SetupStep`] enum and
//! nothing else. No sudo, no `xcode-select -s`: when Xcode exists but Command Line Tools are
//! selected, children get `DEVELOPER_DIR=<Xcode.app>/Contents/Developer` (xcrun honors it —
//! measured 2026-11-29: `DEVELOPER_DIR=/nonexistent xcrun --find clang` → "missing DEVELOPER_DIR
//! path"). One job at a time, output bounded to the last [`MAX_LINES`] lines, cancel kills the
//! child's process group. A job's success is **only** the re-probe saying the step is satisfied
//! (D22) — an exit code alone is never reported as "installed".

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::watch;

use super::{CommandRunner, CumetalStatus, RunOutcome, SystemRunner};
use crate::services::process::{external_command, resolve_cli_path};

/// Mac App Store page for Xcode (fixed; the frontend cannot supply a URL).
pub const XCODE_APP_STORE_URL: &str = "macappstore://apps.apple.com/app/id497799835";
/// https fallback when the `macappstore:` scheme cannot be opened.
pub const XCODE_WEB_URL: &str = "https://apps.apple.com/app/xcode/id497799835";
/// Where Xcode.app is looked for, in order, when the selected developer dir is not an Xcode.
pub const XCODE_CANDIDATES: [&str; 2] = ["/Applications/Xcode.app", "/Applications/Xcode-beta.app"];
/// Homebrew's site; the app never installs Homebrew itself.
pub const HOMEBREW_URL: &str = "https://brew.sh";
/// The install command published on brew.sh, shown for copying only (never run by the app).
pub const HOMEBREW_INSTALL_COMMAND: &str = r#"/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)""#;
pub const CUMETAL_TAP: &str = "lulzx/tap";
pub const CUMETAL_FORMULA: &str = "lulzx/tap/cumetal";

/// Last N output lines kept per job; older lines are counted in `dropped_lines`.
pub const MAX_LINES: usize = 200;
/// Per-line byte cap so one runaway line cannot blow up the IPC payload.
pub const MAX_LINE_BYTES: usize = 1000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Grace period between SIGTERM and SIGKILL to the child's process group.
const KILL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStep {
    MetalToolchain,
    CumetalCli,
}

impl SetupStep {
    fn id(self) -> SetupStepId {
        match self {
            SetupStep::MetalToolchain => SetupStepId::MetalToolchain,
            SetupStep::CumetalCli => SetupStepId::CumetalCli,
        }
    }

    /// Generous: the toolchain is a large Apple download; cumetal pulls llvm and may build.
    pub(crate) fn timeout(self) -> Duration {
        match self {
            SetupStep::MetalToolchain => Duration::from_secs(60 * 60),
            SetupStep::CumetalCli => Duration::from_secs(120 * 60),
        }
    }
}

/// One allowlisted command. `program` is resolved through `resolve_cli_path` (D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SetupCommand {
    pub program: &'static str,
    pub args: &'static [&'static str],
}

const METAL_TOOLCHAIN_PLAN: [SetupCommand; 1] = [SetupCommand {
    program: "xcodebuild",
    args: &["-downloadComponent", "MetalToolchain"],
}];

const CUMETAL_CLI_PLAN: [SetupCommand; 3] = [
    SetupCommand {
        program: "brew",
        args: &["tap", CUMETAL_TAP],
    },
    SetupCommand {
        program: "brew",
        args: &["trust", "--formula", CUMETAL_FORMULA],
    },
    SetupCommand {
        program: "brew",
        args: &["install", CUMETAL_FORMULA],
    },
];

/// The complete allowlist. Nothing else is ever spawned by a setup job.
pub(crate) fn plan(step: SetupStep) -> &'static [SetupCommand] {
    match step {
        SetupStep::MetalToolchain => &METAL_TOOLCHAIN_PLAN,
        SetupStep::CumetalCli => &CUMETAL_CLI_PLAN,
    }
}

impl SetupCommand {
    pub(crate) fn display(&self) -> String {
        std::iter::once(self.program)
            .chain(self.args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What a setup child is spawned with: allowlisted argv + the D58 environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

pub(crate) fn child_env(developer_dir: Option<&str>) -> Vec<(String, String)> {
    developer_dir
        .map(|d| vec![("DEVELOPER_DIR".to_string(), d.to_string())])
        .unwrap_or_default()
}

pub(crate) fn child_spec(
    cmd: &SetupCommand,
    developer_dir: Option<&str>,
    timeout: Duration,
) -> ChildSpec {
    ChildSpec {
        program: cmd.program.to_string(),
        args: cmd.args.iter().map(|a| a.to_string()).collect(),
        env: child_env(developer_dir),
        timeout,
    }
}

// ---------------------------------------------------------------------------------------------
// Xcode detection
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct XcodeDetection {
    /// The Xcode.app that probes and setup children use. None = no Xcode found.
    pub app_path: Option<String>,
    /// `<app>/Contents/Developer` of `app_path`.
    pub developer_dir: Option<String>,
    /// `xcode-select -p` output, or None with `selected_error`.
    pub selected_developer_dir: Option<String>,
    pub selected_error: Option<String>,
    /// The `DEVELOPER_DIR` children get. None = inherit (the selected dir already is this Xcode,
    /// or the app was launched with `DEVELOPER_DIR` pointing at an Xcode).
    pub developer_dir_override: Option<String>,
}

/// `/Applications/Xcode.app/Contents/Developer` → `/Applications/Xcode.app`.
fn app_of_developer_dir(dir: &str) -> Option<String> {
    let app = dir
        .trim_end_matches('/')
        .strip_suffix("/Contents/Developer")?;
    app.ends_with(".app").then(|| app.to_string())
}

/// Pure choice of the Xcode to use. `is_dir` is injected so tests need no real Xcode.
pub(crate) fn choose_xcode(
    selected: Result<String, String>,
    inherited_developer_dir: Option<String>,
    is_dir: impl Fn(&Path) -> bool,
) -> XcodeDetection {
    let (selected_developer_dir, selected_error) = match selected {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e)),
    };
    let found = |dir: &str| app_of_developer_dir(dir).filter(|_| is_dir(Path::new(dir)));
    let mut out = XcodeDetection {
        app_path: None,
        developer_dir: None,
        selected_developer_dir: selected_developer_dir.clone(),
        selected_error,
        developer_dir_override: None,
    };
    // An inherited DEVELOPER_DIR wins over xcode-select for every child, so honor it as-is.
    if let Some(dir) = inherited_developer_dir.filter(|d| !d.trim().is_empty()) {
        if let Some(app) = found(&dir) {
            out.app_path = Some(app);
            out.developer_dir = Some(dir);
            return out;
        }
    }
    if let Some(dir) = selected_developer_dir {
        if let Some(app) = found(&dir) {
            out.app_path = Some(app);
            out.developer_dir = Some(dir);
            return out;
        }
    }
    for app in XCODE_CANDIDATES {
        let dir = format!("{app}/Contents/Developer");
        if is_dir(Path::new(&dir)) {
            out.app_path = Some(app.to_string());
            out.developer_dir = Some(dir.clone());
            out.developer_dir_override = Some(dir);
            return out;
        }
    }
    out
}

/// Read-only: `xcode-select -p` + directory checks. Never changes the selection.
pub(crate) async fn detect_xcode<R: CommandRunner>(runner: &R) -> XcodeDetection {
    let selected = match runner.run("xcode-select", &["-p"], PROBE_TIMEOUT).await {
        RunOutcome::Finished {
            success: true,
            stdout,
            ..
        } if !stdout.trim().is_empty() => Ok(stdout.trim().to_string()),
        RunOutcome::Finished {
            exit_code, stderr, ..
        } => Err(format!(
            "xcode-select -p failed (exit code {exit_code:?}): {}",
            stderr.trim()
        )),
        RunOutcome::SpawnFailed(e) => Err(e),
        RunOutcome::TimedOut => Err("xcode-select -p timed out".to_string()),
    };
    let inherited = std::env::var("DEVELOPER_DIR").ok();
    choose_xcode(selected, inherited, |p| p.is_dir())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstLaunchState {
    /// `xcodebuild -checkFirstLaunchStatus` exited 0.
    Ok,
    /// It exited nonzero: license or first-launch tasks pending (or another Xcode-side error —
    /// the output is shown verbatim, not interpreted).
    NeedsAttention,
    /// It could not run or timed out; nothing is known.
    Unknown,
    /// No Xcode, nothing to check.
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirstLaunchCheck {
    pub state: FirstLaunchState,
    pub exit_code: Option<i32>,
    pub detail: Option<String>,
}

pub(crate) fn first_launch_from(outcome: RunOutcome) -> FirstLaunchCheck {
    match outcome {
        RunOutcome::Finished {
            exit_code: Some(0),
            success: true,
            ..
        } => FirstLaunchCheck {
            state: FirstLaunchState::Ok,
            exit_code: Some(0),
            detail: None,
        },
        RunOutcome::Finished {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            let (text, _) = super::excerpt(&stdout, &stderr);
            FirstLaunchCheck {
                state: FirstLaunchState::NeedsAttention,
                exit_code,
                detail: (!text.is_empty()).then_some(text),
            }
        }
        RunOutcome::SpawnFailed(e) => FirstLaunchCheck {
            state: FirstLaunchState::Unknown,
            exit_code: None,
            detail: Some(e),
        },
        RunOutcome::TimedOut => FirstLaunchCheck {
            state: FirstLaunchState::Unknown,
            exit_code: None,
            detail: Some(format!(
                "xcodebuild -checkFirstLaunchStatus timed out after {}s",
                FIRST_LAUNCH_TIMEOUT.as_secs()
            )),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Step derivation
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStepId {
    Xcode,
    MetalToolchain,
    CumetalCli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStepState {
    /// The probe shows it satisfied.
    Done,
    /// Actionable now (a button).
    Pending,
    /// An earlier step is not done.
    Blocked,
    /// Needs something the app does not run (Homebrew missing).
    Manual,
    /// Present but needs the user's attention (Xcode first launch / license).
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupStepStatus {
    pub step: SetupStepId,
    pub state: SetupStepState,
    /// The probe evidence behind `state` (verbatim error, path), never invented.
    pub detail: Option<String>,
}

/// Copyable equivalents of what the buttons run, derived from [`plan`] so they cannot drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManualCommands {
    pub metal_toolchain: Vec<String>,
    pub cumetal_cli: Vec<String>,
    pub homebrew: Vec<String>,
}

pub(crate) fn manual_commands(developer_dir: Option<&str>) -> ManualCommands {
    let prefix = developer_dir
        .map(|d| format!("DEVELOPER_DIR={d} "))
        .unwrap_or_default();
    let lines = |step| {
        plan(step)
            .iter()
            .map(|c| format!("{prefix}{}", c.display()))
            .collect()
    };
    ManualCommands {
        metal_toolchain: lines(SetupStep::MetalToolchain),
        cumetal_cli: lines(SetupStep::CumetalCli),
        homebrew: vec![HOMEBREW_INSTALL_COMMAND.to_string()],
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CumetalSetupStatus {
    pub xcode: XcodeDetection,
    pub first_launch: FirstLaunchCheck,
    pub brew_path: Option<String>,
    pub brew_error: Option<String>,
    /// The D50 probe, run with the same `DEVELOPER_DIR`.
    pub probe: CumetalStatus,
    pub steps: Vec<SetupStepStatus>,
    pub manual_commands: ManualCommands,
}

impl CumetalSetupStatus {
    pub(crate) fn step(&self, id: SetupStepId) -> &SetupStepStatus {
        self.steps
            .iter()
            .find(|s| s.step == id)
            .expect("derive_steps always returns all three steps")
    }
}

pub(crate) fn derive_steps(
    xcode: &XcodeDetection,
    first_launch: &FirstLaunchCheck,
    brew: &Result<String, String>,
    probe: &CumetalStatus,
) -> Vec<SetupStepStatus> {
    let xcode_step = match (&xcode.app_path, first_launch.state) {
        (None, _) => SetupStepStatus {
            step: SetupStepId::Xcode,
            state: SetupStepState::Pending,
            detail: xcode
                .selected_developer_dir
                .clone()
                .or(xcode.selected_error.clone()),
        },
        (Some(app), FirstLaunchState::Ok) => SetupStepStatus {
            step: SetupStepId::Xcode,
            state: SetupStepState::Done,
            detail: Some(app.clone()),
        },
        (Some(app), _) => SetupStepStatus {
            step: SetupStepId::Xcode,
            state: SetupStepState::Attention,
            detail: first_launch.detail.clone().or(Some(app.clone())),
        },
    };

    let tc = &probe.metal_toolchain;
    let toolchain_done = tc.metal.is_some() && tc.metallib.is_some();
    let toolchain_step = if toolchain_done {
        SetupStepStatus {
            step: SetupStepId::MetalToolchain,
            state: SetupStepState::Done,
            detail: tc.metal.clone(),
        }
    } else if xcode.app_path.is_none() {
        SetupStepStatus {
            step: SetupStepId::MetalToolchain,
            state: SetupStepState::Blocked,
            detail: None,
        }
    } else {
        SetupStepStatus {
            step: SetupStepId::MetalToolchain,
            state: SetupStepState::Pending,
            detail: tc.metal_error.clone().or(tc.metallib_error.clone()),
        }
    };

    let cli_done = probe.cumetal_path.is_some() && probe.cumetalc_path.is_some();
    let cli_step = if cli_done {
        SetupStepStatus {
            step: SetupStepId::CumetalCli,
            state: SetupStepState::Done,
            detail: probe.cumetal_path.clone(),
        }
    } else if !toolchain_done {
        SetupStepStatus {
            step: SetupStepId::CumetalCli,
            state: SetupStepState::Blocked,
            detail: None,
        }
    } else if let Err(e) = brew {
        SetupStepStatus {
            step: SetupStepId::CumetalCli,
            state: SetupStepState::Manual,
            detail: Some(e.clone()),
        }
    } else {
        SetupStepStatus {
            step: SetupStepId::CumetalCli,
            state: SetupStepState::Pending,
            detail: probe.cumetal_error.clone().or(probe.cumetalc_error.clone()),
        }
    };

    vec![xcode_step, toolchain_step, cli_step]
}

pub(crate) fn assemble_status(
    xcode: XcodeDetection,
    first_launch: FirstLaunchCheck,
    brew: Result<String, String>,
    probe: CumetalStatus,
) -> CumetalSetupStatus {
    let steps = derive_steps(&xcode, &first_launch, &brew, &probe);
    let manual_commands = manual_commands(xcode.developer_dir_override.as_deref());
    let (brew_path, brew_error) = match brew {
        Ok(p) => (Some(p), None),
        Err(e) => (None, Some(e)),
    };
    CumetalSetupStatus {
        xcode,
        first_launch,
        brew_path,
        brew_error,
        probe,
        steps,
        manual_commands,
    }
}

/// Read-only probe of everything the panel shows. Installs nothing.
pub async fn system_setup_status() -> CumetalSetupStatus {
    let xcode = detect_xcode(&SystemRunner::default()).await;
    let runner = SystemRunner::with_developer_dir(xcode.developer_dir_override.clone());
    let first_launch = if xcode.app_path.is_some() {
        first_launch_from(
            runner
                .run(
                    "xcodebuild",
                    &["-checkFirstLaunchStatus"],
                    FIRST_LAUNCH_TIMEOUT,
                )
                .await,
        )
    } else {
        FirstLaunchCheck {
            state: FirstLaunchState::NotApplicable,
            exit_code: None,
            detail: None,
        }
    };
    let brew = resolve_cli_path("brew").map(|p| p.to_string_lossy().into_owned());
    let probe = super::probe_for(&xcode).await;
    assemble_status(xcode, first_launch, brew, probe)
}

// ---------------------------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupJobState {
    Running,
    /// The re-probe shows the step satisfied — the only "installed" claim.
    Verified,
    /// Finished (any exit) but the re-probe does not show the step satisfied.
    NotVerified,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupJob {
    pub id: u64,
    pub step: SetupStep,
    pub state: SetupJobState,
    /// Last `MAX_LINES` lines of stdout+stderr, verbatim (each ≤ `MAX_LINE_BYTES`).
    pub lines: VecDeque<String>,
    pub dropped_lines: u64,
    pub current_command: Option<String>,
    /// Exit code of the last command that ran (None while running / on spawn failure).
    pub exit_code: Option<i32>,
    /// Why the commands stopped early (spawn failure, timeout, nonzero exit), verbatim.
    pub error: Option<String>,
    /// From the re-probe after the job ended. None while running.
    pub step_satisfied: Option<bool>,
    /// Re-probe evidence for this step (its `detail`).
    pub probe_detail: Option<String>,
    /// The full status from that re-probe, so the panel need not probe again.
    pub final_status: Option<CumetalSetupStatus>,
    pub started_at_unix: u64,
    pub finished_at_unix: Option<u64>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl SetupJob {
    fn new(id: u64, step: SetupStep) -> Self {
        Self {
            id,
            step,
            state: SetupJobState::Running,
            lines: VecDeque::new(),
            dropped_lines: 0,
            current_command: None,
            exit_code: None,
            error: None,
            step_satisfied: None,
            probe_detail: None,
            final_status: None,
            started_at_unix: now_unix(),
            finished_at_unix: None,
        }
    }

    pub(crate) fn push_line(&mut self, line: &str) {
        let mut line = line.trim_end().to_string();
        if line.len() > MAX_LINE_BYTES {
            let mut end = MAX_LINE_BYTES;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push('…');
        }
        self.lines.push_back(line);
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.dropped_lines += 1;
        }
    }
}

/// Shared handle the streaming runner writes output lines into.
#[derive(Clone)]
pub(crate) struct JobLog(Arc<Mutex<Option<SetupJob>>>);

impl JobLog {
    pub(crate) fn push(&self, line: &str) {
        self.update(|j| j.push_line(line));
    }
    fn update(&self, f: impl FnOnce(&mut SetupJob)) {
        if let Ok(mut guard) = self.0.lock() {
            if let Some(job) = guard.as_mut() {
                f(job);
            }
        }
    }
}

pub(crate) enum ChildOutcome {
    Exited(Option<i32>),
    SpawnFailed(String),
    TimedOut,
    Cancelled,
}

/// Injected so tests run jobs with no real xcodebuild/brew.
pub(crate) trait SetupRunner: Clone + Send + Sync + 'static {
    fn run_child(
        &self,
        spec: ChildSpec,
        log: JobLog,
        cancel: watch::Receiver<bool>,
    ) -> impl std::future::Future<Output = ChildOutcome> + Send;
    fn probe(&self) -> impl std::future::Future<Output = CumetalSetupStatus> + Send;
}

/// Managed Tauri state. One job at a time; the last finished job stays readable.
#[derive(Default)]
pub struct CumetalSetupState {
    busy: Arc<AtomicBool>,
    job: Arc<Mutex<Option<SetupJob>>>,
    cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
    next_id: AtomicU64,
}

pub const ALREADY_RUNNING: &str = "A CuMetal setup step is already running.";

/// Releases the single-job slot however the job ends (including a panic in the task).
struct BusyGuard(Arc<AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl CumetalSetupState {
    pub fn current_job(&self) -> Result<Option<SetupJob>, String> {
        self.job
            .lock()
            .map(|j| j.clone())
            .map_err(|e| format!("Cannot read CuMetal setup job: {e}"))
    }

    /// Signals the running job to stop. Returns false if nothing is running.
    pub fn cancel(&self) -> Result<bool, String> {
        if !self.busy.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let guard = self
            .cancel
            .lock()
            .map_err(|e| format!("Cannot cancel CuMetal setup job: {e}"))?;
        Ok(guard.as_ref().is_some_and(|tx| tx.send(true).is_ok()))
    }

    /// Re-probes first and refuses unless the step is `pending` — the backend, not the button,
    /// decides whether a step may run (Xcode missing / Homebrew missing / already done → Err).
    pub(crate) async fn start<R: SetupRunner>(
        &self,
        runner: R,
        step: SetupStep,
    ) -> Result<SetupJob, String> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ALREADY_RUNNING.to_string());
        }
        let busy = BusyGuard(self.busy.clone());
        let status = runner.probe().await;
        let current = status.step(step.id());
        if current.state != SetupStepState::Pending {
            return Err(format!(
                "CuMetal setup step {step:?} cannot run now: state is {:?}{}",
                current.state,
                current
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            ));
        }
        let developer_dir = status.xcode.developer_dir_override.clone();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let job = SetupJob::new(id, step);
        let (tx, rx) = watch::channel(false);
        *self
            .job
            .lock()
            .map_err(|e| format!("Cannot record CuMetal setup job: {e}"))? = Some(job.clone());
        *self
            .cancel
            .lock()
            .map_err(|e| format!("Cannot record CuMetal setup job: {e}"))? = Some(tx);
        let log = JobLog(self.job.clone());
        tokio::spawn(run_job(runner, step, developer_dir, log, rx, busy));
        Ok(job)
    }
}

async fn run_job<R: SetupRunner>(
    runner: R,
    step: SetupStep,
    developer_dir: Option<String>,
    log: JobLog,
    cancel: watch::Receiver<bool>,
    _busy: BusyGuard,
) {
    if let Some(dir) = &developer_dir {
        log.push(&format!("DEVELOPER_DIR={dir}"));
    }
    let mut cancelled = false;
    let mut exit_code = None;
    let mut error = None;
    for cmd in plan(step) {
        if *cancel.borrow() {
            cancelled = true;
            break;
        }
        let display = cmd.display();
        log.update(|j| j.current_command = Some(display.clone()));
        log.push(&format!("$ {display}"));
        let spec = child_spec(cmd, developer_dir.as_deref(), step.timeout());
        match runner.run_child(spec, log.clone(), cancel.clone()).await {
            ChildOutcome::Exited(Some(0)) => exit_code = Some(0),
            ChildOutcome::Exited(code) => {
                exit_code = code;
                error = Some(format!("`{display}` exited with code {code:?}"));
                break;
            }
            ChildOutcome::SpawnFailed(e) => {
                exit_code = None;
                error = Some(e);
                break;
            }
            ChildOutcome::TimedOut => {
                exit_code = None;
                error = Some(format!(
                    "`{display}` timed out after {} min",
                    step.timeout().as_secs() / 60
                ));
                break;
            }
            ChildOutcome::Cancelled => {
                cancelled = true;
                break;
            }
        }
    }
    log.update(|j| j.current_command = None);
    log.push("Re-checking CuMetal status…");
    let status = runner.probe().await;
    let probe_step = status.step(step.id()).clone();
    let satisfied = probe_step.state == SetupStepState::Done;
    log.update(|j| {
        j.exit_code = exit_code;
        j.error = error;
        j.step_satisfied = Some(satisfied);
        j.probe_detail = probe_step.detail.clone();
        j.state = if cancelled {
            SetupJobState::Cancelled
        } else if satisfied {
            SetupJobState::Verified
        } else {
            SetupJobState::NotVerified
        };
        j.final_status = Some(status);
        j.finished_at_unix = Some(now_unix());
    });
}

// ---------------------------------------------------------------------------------------------
// System runner
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(crate) struct SystemSetupRunner;

impl SystemSetupRunner {
    /// The exact `Command` a setup child is spawned with (tests inspect argv/env without running).
    pub(crate) fn command(spec: &ChildSpec) -> Result<tokio::process::Command, String> {
        let mut cmd = external_command(&spec.program)?;
        cmd.args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Own process group so cancel can kill brew's/xcodebuild's children too.
            .process_group(0)
            .kill_on_drop(true);
        Ok(cmd)
    }
}

async fn pump<S: AsyncRead + Unpin>(stream: S, log: JobLog) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                // Progress bars rewrite the line with '\r'; keep the latest segment.
                let line = text
                    .split('\r')
                    .map(str::trim_end)
                    .rfind(|s| !s.is_empty())
                    .unwrap_or("");
                if !line.is_empty() {
                    log.push(line);
                }
            }
        }
    }
}

fn signal_group(pid: Option<u32>, signal: i32) {
    if let Some(pid) = pid.filter(|p| *p != 0 && *p <= i32::MAX as u32) {
        // SAFETY: plain syscall; the group was created by `process_group(0)` for this child.
        unsafe {
            libc::killpg(pid as i32, signal);
        }
    }
}

async fn stop_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    signal_group(pid, libc::SIGTERM);
    if tokio::time::timeout(KILL_GRACE, child.wait())
        .await
        .is_err()
    {
        signal_group(pid, libc::SIGKILL);
        let _ = child.kill().await;
    }
}

impl SetupRunner for SystemSetupRunner {
    async fn run_child(
        &self,
        spec: ChildSpec,
        log: JobLog,
        mut cancel: watch::Receiver<bool>,
    ) -> ChildOutcome {
        let mut cmd = match Self::command(&spec) {
            Ok(c) => c,
            Err(e) => return ChildOutcome::SpawnFailed(e),
        };
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return ChildOutcome::SpawnFailed(format!("failed to run '{}': {e}", spec.program))
            }
        };
        let pid = child.id();
        let out = child
            .stdout
            .take()
            .map(|s| tokio::spawn(pump(s, log.clone())));
        let err = child
            .stderr
            .take()
            .map(|s| tokio::spawn(pump(s, log.clone())));
        let cancelled = async {
            // A dropped sender is not a cancel request.
            if cancel.wait_for(|c| *c).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let outcome = tokio::select! {
            r = child.wait() => match r {
                Ok(status) => ChildOutcome::Exited(status.code()),
                Err(e) => ChildOutcome::SpawnFailed(format!("waiting for '{}' failed: {e}", spec.program)),
            },
            _ = tokio::time::sleep(spec.timeout) => {
                stop_child(&mut child, pid).await;
                ChildOutcome::TimedOut
            }
            _ = cancelled => {
                stop_child(&mut child, pid).await;
                ChildOutcome::Cancelled
            }
        };
        for task in [out, err].into_iter().flatten() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        outcome
    }

    async fn probe(&self) -> CumetalSetupStatus {
        system_setup_status().await
    }
}

#[cfg(test)]
mod tests;
