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
//!    `brew install lulzx/tap/cumetal`. The trust scope is that one formula. Offered only when the
//!    `xcode-select` selection already is the Xcode the probes use: Homebrew strips
//!    `DEVELOPER_DIR`, so under an override the formula would see CLT and odie after installing
//!    llvm. Then the step is `attention` with a copyable `sudo xcode-select -s …` the user runs.
//!
//! Every argv is a compile-time constant ([`plan`]); the frontend picks a [`SetupStep`] enum and
//! nothing else. The app never runs sudo or `xcode-select -s`: when Xcode exists but Command Line
//! Tools are selected, the xcrun/xcodebuild children (probes, Metal Toolchain) get
//! `DEVELOPER_DIR=<Xcode.app>/Contents/Developer` (measured 2026-11-29: a bogus value makes both
//! `xcrun --find clang` and `xcodebuild -version` fail with "missing DEVELOPER_DIR path"). One
//! job at a time, output bounded to the last [`MAX_LINES`] lines, cancel kills the child's
//! process group. A job's success is **only** the re-probe saying the step is satisfied
//! (D22) — an exit code alone is never reported as "installed".

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

use super::{CommandRunner, CumetalStatus, DeveloperDirEnv, RunOutcome, SystemRunner};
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
    pub env_remove: Vec<String>,
    pub timeout: Duration,
}

/// The `DEVELOPER_DIR` policy per step. The Metal Toolchain step is a direct `xcodebuild` child,
/// which honors `DEVELOPER_DIR` (measured: `DEVELOPER_DIR=/nonexistent/Dev xcodebuild -version`
/// → "missing DEVELOPER_DIR path"). The brew step gets none: Homebrew strips it anyway, and the
/// step is only offered when the selection already is the Xcode (`homebrew_selection_mismatch`).
pub(crate) fn step_env(step: SetupStep, xcode: &XcodeDetection) -> DeveloperDirEnv {
    match step {
        SetupStep::MetalToolchain => DeveloperDirEnv::from_xcode(xcode),
        SetupStep::CumetalCli => DeveloperDirEnv::default(),
    }
}

pub(crate) fn child_spec(
    cmd: &SetupCommand,
    dev: &DeveloperDirEnv,
    timeout: Duration,
) -> ChildSpec {
    let env = dev
        .set
        .as_ref()
        .map(|d| vec![("DEVELOPER_DIR".to_string(), d.clone())])
        .unwrap_or_default();
    let env_remove = if dev.set.is_none() && dev.clear {
        vec!["DEVELOPER_DIR".to_string()]
    } else {
        Vec::new()
    };
    ChildSpec {
        program: cmd.program.to_string(),
        args: cmd.args.iter().map(|a| a.to_string()).collect(),
        env,
        env_remove,
        timeout,
    }
}

// ---------------------------------------------------------------------------------------------
// Xcode detection
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct XcodeDetection {
    /// The Xcode.app that probes and setup children use. None = no Xcode found.
    pub app_path: Option<String>,
    /// `<app>/Contents/Developer` of `app_path`.
    pub developer_dir: Option<String>,
    /// `xcode-select -p` run with `DEVELOPER_DIR` removed: the system selection, which is what
    /// Homebrew sees (it filters `DEVELOPER_DIR` out). None with `selected_error`.
    pub selected_developer_dir: Option<String>,
    pub selected_error: Option<String>,
    /// The `DEVELOPER_DIR` xcrun/xcodebuild children get. None = they use the selection.
    pub developer_dir_override: Option<String>,
    /// The `DEVELOPER_DIR` the app itself was launched with, if any (reported verbatim).
    pub inherited_developer_dir: Option<String>,
    /// True when an inherited value was rejected (not an Xcode) and no override replaces it:
    /// children get it removed, so they see exactly the selection reported above.
    pub clear_inherited_developer_dir: bool,
    /// True when the Xcode the probes use is not the system selection. Homebrew strips
    /// `DEVELOPER_DIR` (`extend/ENV/shared.rb` SANITIZED_VARS, the `xcrun` shim unsets it), so
    /// the cumetal formula would see the selection (CLT) and odie — the brew step is not offered.
    pub homebrew_selection_mismatch: bool,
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
    let inherited = inherited_developer_dir.filter(|d| !d.trim().is_empty());
    let mut out = XcodeDetection {
        app_path: None,
        developer_dir: None,
        selected_developer_dir: selected_developer_dir.clone(),
        selected_error,
        developer_dir_override: None,
        inherited_developer_dir: inherited.clone(),
        clear_inherited_developer_dir: false,
        homebrew_selection_mismatch: false,
    };
    // Every child either gets the Xcode we report (set explicitly) or has an inherited value we
    // rejected removed — never a DEVELOPER_DIR the panel does not show.
    let chosen = inherited
        .as_deref()
        .and_then(|dir| found(dir).map(|app| (app, dir.to_string(), true)))
        .or_else(|| {
            selected_developer_dir
                .as_deref()
                .and_then(|dir| found(dir).map(|app| (app, dir.to_string(), false)))
        })
        .or_else(|| {
            XCODE_CANDIDATES.iter().find_map(|app| {
                let dir = format!("{app}/Contents/Developer");
                is_dir(Path::new(&dir)).then(|| (app.to_string(), dir, true))
            })
        });
    match chosen {
        Some((app, dir, explicit)) => {
            out.app_path = Some(app);
            out.developer_dir = Some(dir.clone());
            if explicit {
                out.developer_dir_override = Some(dir);
            } else {
                out.clear_inherited_developer_dir = inherited.is_some();
            }
        }
        None => out.clear_inherited_developer_dir = inherited.is_some(),
    }
    let norm = |d: &str| d.trim_end_matches('/').to_string();
    out.homebrew_selection_mismatch = match (&out.developer_dir, &selected_developer_dir) {
        (Some(used), Some(sel)) => norm(used) != norm(sel),
        (Some(_), None) => true,
        (None, _) => false,
    };
    out
}

/// `sudo xcode-select -s …` the user may run themselves so Homebrew sees the same Xcode.
/// Shown for copying only; the app never runs sudo.
pub(crate) fn xcode_select_command(xcode: &XcodeDetection) -> Option<String> {
    xcode
        .developer_dir
        .as_deref()
        .filter(|_| xcode.homebrew_selection_mismatch)
        .map(|dir| format!("sudo xcode-select -s {dir}"))
}

/// Production detection: `xcode-select -p` with `DEVELOPER_DIR` removed (the system selection).
pub(crate) async fn detect_xcode_system() -> XcodeDetection {
    detect_xcode(&SystemRunner::with_developer_dir(
        super::DeveloperDirEnv::cleared(),
    ))
    .await
}

/// Read-only: `xcode-select -p` + directory checks. Never changes the selection. The runner must
/// not inject `DEVELOPER_DIR` (see [`detect_xcode_system`]).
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
#[cfg_attr(test, derive(specta::Type))]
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
#[cfg_attr(test, derive(specta::Type))]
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
#[cfg_attr(test, derive(specta::Type))]
pub enum SetupStepId {
    Xcode,
    MetalToolchain,
    CumetalCli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(specta::Type))]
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
#[cfg_attr(test, derive(specta::Type))]
pub struct SetupStepStatus {
    pub step: SetupStepId,
    pub state: SetupStepState,
    /// The probe evidence behind `state` (verbatim error, path), never invented.
    pub detail: Option<String>,
}

/// Copyable equivalents of what the buttons run, derived from [`plan`] so they cannot drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ManualCommands {
    pub metal_toolchain: Vec<String>,
    /// No `DEVELOPER_DIR=` prefix: Homebrew strips it, so it would be a false promise.
    pub cumetal_cli: Vec<String>,
    pub homebrew: Vec<String>,
    /// `sudo xcode-select -s <Xcode>/Contents/Developer` when Homebrew would see another
    /// developer dir than the probes; empty otherwise. The user runs it; the app never does.
    pub xcode_select: Vec<String>,
}

pub(crate) fn manual_commands(xcode: &XcodeDetection) -> ManualCommands {
    let toolchain_prefix = xcode
        .developer_dir_override
        .as_deref()
        .map(|d| format!("DEVELOPER_DIR={d} "))
        .unwrap_or_default();
    let lines = |step, prefix: &str| {
        plan(step)
            .iter()
            .map(|c| format!("{prefix}{}", c.display()))
            .collect()
    };
    ManualCommands {
        metal_toolchain: lines(SetupStep::MetalToolchain, &toolchain_prefix),
        cumetal_cli: lines(SetupStep::CumetalCli, ""),
        homebrew: vec![HOMEBREW_INSTALL_COMMAND.to_string()],
        xcode_select: xcode_select_command(xcode).into_iter().collect(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(specta::Type))]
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
    } else if xcode.app_path.is_none() || first_launch.state == FirstLaunchState::NeedsAttention {
        // Xcode reported pending license/first-launch tasks: finish those first. An `unknown`
        // check (it could not run) does not block — nothing is known either way.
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
    } else if let Some(cmd) = xcode_select_command(xcode) {
        // B1: Homebrew strips DEVELOPER_DIR, so the formula's `xcrun --find metal` would use the
        // selection and odie after installing llvm. Not offered until the selection is this Xcode.
        SetupStepStatus {
            step: SetupStepId::CumetalCli,
            state: SetupStepState::Attention,
            detail: Some(format!(
                "Homebrew ignores DEVELOPER_DIR; the selected developer dir is {}. Run: {cmd}",
                xcode.selected_developer_dir.as_deref().unwrap_or("unknown")
            )),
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
    let manual_commands = manual_commands(&xcode);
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
    let xcode = detect_xcode_system().await;
    let runner = SystemRunner::with_developer_dir(super::DeveloperDirEnv::from_xcode(&xcode));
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
    /// Exit code of the last command that ran (None while running, on spawn failure or signal).
    pub exit_code: Option<i32>,
    /// Signal that terminated the last command, if it did not exit normally.
    pub signal: Option<i32>,
    /// Why the commands stopped early (spawn failure, timeout, nonzero exit, signal), verbatim.
    pub error: Option<String>,
    /// From the re-probe after the job ended. None while running.
    pub step_satisfied: Option<bool>,
    /// Re-probe evidence for this step (its `detail`).
    pub probe_detail: Option<String>,
    /// The full status from that re-probe, so the panel need not probe again.
    pub final_status: Option<CumetalSetupStatus>,
    pub started_at_unix: u64,
    pub finished_at_unix: Option<u64>,
    /// Process group of the running child, so app exit can kill it (not serialized).
    #[serde(skip)]
    pgid: Option<u32>,
    /// Stream whose last line ended in '\r' (a progress line the next one replaces).
    #[serde(skip)]
    cr_stream: Option<u8>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cap_line(line: &str) -> String {
    let mut line = line.trim_end().to_string();
    if line.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push('…');
    }
    line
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
            signal: None,
            error: None,
            step_satisfied: None,
            probe_detail: None,
            final_status: None,
            started_at_unix: now_unix(),
            finished_at_unix: None,
            pgid: None,
            cr_stream: None,
        }
    }

    pub(crate) fn push_line(&mut self, line: &str) {
        self.cr_stream = None;
        self.lines.push_back(cap_line(line));
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.dropped_lines += 1;
        }
    }

    /// A line from a child stream. A line ended by '\r' is progress: the next line from the
    /// same stream replaces it, so a progress bar shows live without flooding the buffer.
    pub(crate) fn push_stream_line(&mut self, stream: u8, line: &str, ended_by_cr: bool) {
        if self.cr_stream == Some(stream) && !self.lines.is_empty() {
            self.lines.pop_back();
        }
        self.push_line(line);
        self.cr_stream = ended_by_cr.then_some(stream);
    }
}

/// Shared handle the streaming runner writes output lines into.
#[derive(Clone)]
pub(crate) struct JobLog(Arc<Mutex<Option<SetupJob>>>);

impl JobLog {
    pub(crate) fn push(&self, line: &str) {
        self.update(|j| j.push_line(line));
    }
    pub(crate) fn push_stream(&self, stream: u8, line: &str, ended_by_cr: bool) {
        self.update(|j| j.push_stream_line(stream, line, ended_by_cr));
    }
    /// An empty "\n" after a "\r" line ends that progress line (it stays).
    pub(crate) fn end_progress(&self, stream: u8) {
        self.update(|j| {
            if j.cr_stream == Some(stream) {
                j.cr_stream = None;
            }
        });
    }
    pub(crate) fn set_pgid(&self, pgid: Option<u32>) {
        self.update(|j| j.pgid = pgid);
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
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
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
    /// Set by `cancel` while busy; read by `start` so a cancel during its pre-start re-probe
    /// prevents the job instead of being lost.
    cancel_requested: Arc<AtomicBool>,
    job: Arc<Mutex<Option<SetupJob>>>,
    cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
    next_id: AtomicU64,
}

pub const ALREADY_RUNNING: &str = "A CuMetal setup step is already running.";
pub const CANCELLED_BEFORE_START: &str =
    "The CuMetal setup step was cancelled before it started; nothing was run.";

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

    /// Requests a stop. Returns false if nothing is running. While `start` is still re-probing,
    /// the request makes that `start` return `CANCELLED_BEFORE_START` instead of running.
    pub fn cancel(&self) -> Result<bool, String> {
        if !self.busy.load(Ordering::SeqCst) {
            return Ok(false);
        }
        self.cancel_requested.store(true, Ordering::SeqCst);
        let guard = self
            .cancel
            .lock()
            .map_err(|e| format!("Cannot cancel CuMetal setup job: {e}"))?;
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(true);
        }
        Ok(true)
    }

    /// App exit: SIGKILL the running child's whole process group (brew/cmake grandchildren too).
    pub fn kill_active_group(&self) {
        let pgid = self
            .job
            .lock()
            .ok()
            .and_then(|j| j.as_ref().and_then(|j| j.pgid));
        signal_group(pgid, libc::SIGKILL);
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
        self.cancel_requested.store(false, Ordering::SeqCst);
        // The previous job's sender must not swallow a cancel aimed at this one.
        *self
            .cancel
            .lock()
            .map_err(|e| format!("Cannot record CuMetal setup job: {e}"))? = None;
        let status = runner.probe().await;
        if self.cancel_requested.load(Ordering::SeqCst) {
            return Err(CANCELLED_BEFORE_START.to_string());
        }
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
        let env = step_env(step, &status.xcode);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let job = SetupJob::new(id, step);
        let (tx, rx) = watch::channel(false);
        *self
            .job
            .lock()
            .map_err(|e| format!("Cannot record CuMetal setup job: {e}"))? = Some(job.clone());
        {
            let mut guard = self
                .cancel
                .lock()
                .map_err(|e| format!("Cannot record CuMetal setup job: {e}"))?;
            // A cancel that landed between the check above and here still stops the job
            // before its first command (run_job checks the flag first).
            if self.cancel_requested.load(Ordering::SeqCst) {
                let _ = tx.send(true);
            }
            *guard = Some(tx);
        }
        let log = JobLog(self.job.clone());
        tokio::spawn(run_job(runner, step, env, log, rx, busy));
        Ok(job)
    }
}

async fn run_job<R: SetupRunner>(
    runner: R,
    step: SetupStep,
    env: DeveloperDirEnv,
    log: JobLog,
    cancel: watch::Receiver<bool>,
    _busy: BusyGuard,
) {
    if let Some(dir) = &env.set {
        log.push(&format!("DEVELOPER_DIR={dir}"));
    }
    let mut cancelled = false;
    let mut exit_code = None;
    let mut signal = None;
    let mut error = None;
    for cmd in plan(step) {
        if *cancel.borrow() {
            cancelled = true;
            break;
        }
        let display = cmd.display();
        log.update(|j| j.current_command = Some(display.clone()));
        log.push(&format!("$ {display}"));
        let spec = child_spec(cmd, &env, step.timeout());
        match runner.run_child(spec, log.clone(), cancel.clone()).await {
            ChildOutcome::Exited { code: Some(0), .. } => exit_code = Some(0),
            ChildOutcome::Exited { code, signal: sig } => {
                exit_code = code;
                signal = sig;
                error = Some(match (code, sig) {
                    (Some(c), _) => format!("`{display}` exited with code {c}"),
                    (None, Some(s)) => format!("`{display}` was terminated by signal {s}"),
                    (None, None) => format!("`{display}` ended without an exit code or signal"),
                });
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
        j.signal = signal;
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
        cmd.args(&spec.args);
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
        cmd.envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Own process group so cancel can kill brew's/xcodebuild's children too.
            .process_group(0)
            .kill_on_drop(true);
        Ok(cmd)
    }
}

fn flush_line(log: &JobLog, stream: u8, line: &mut Vec<u8>, ended_by_cr: bool) {
    if line.is_empty() {
        if !ended_by_cr {
            log.end_progress(stream);
        }
        return;
    }
    let text = String::from_utf8_lossy(line);
    log.push_stream(stream, &text, ended_by_cr);
    line.clear();
}

/// Reads a child stream in fixed chunks. '\n' and '\r' both end a line, and a line never holds
/// more than `MAX_LINE_BYTES + 1` bytes (the rest is dropped until the next break), so
/// `\r`-only progress output can neither grow memory nor stay invisible.
pub(crate) async fn pump<S: AsyncRead + Unpin>(mut stream: S, log: JobLog, stream_id: u8) {
    let mut chunk = [0u8; 4096];
    let mut line: Vec<u8> = Vec::with_capacity(256);
    loop {
        let n = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &byte in &chunk[..n] {
            match byte {
                b'\n' => flush_line(&log, stream_id, &mut line, false),
                b'\r' => flush_line(&log, stream_id, &mut line, true),
                // One byte over the cap makes `cap_line` mark the truncation.
                _ if line.len() <= MAX_LINE_BYTES => line.push(byte),
                _ => {}
            }
        }
    }
    flush_line(&log, stream_id, &mut line, false);
}

fn signal_group(pid: Option<u32>, signal: i32) {
    if let Some(pid) = pid.filter(|p| *p != 0 && *p <= i32::MAX as u32) {
        // SAFETY: plain syscall; the group was created by `process_group(0)` for this child.
        unsafe {
            libc::killpg(pid as i32, signal);
        }
    }
}

/// SIGTERM the group, wait up to `KILL_GRACE` for the leader, then SIGKILL the group anyway:
/// the leader may exit on TERM while brew's/cmake's grandchildren linger.
async fn stop_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    signal_group(pid, libc::SIGTERM);
    let exited = tokio::time::timeout(KILL_GRACE, child.wait()).await.is_ok();
    signal_group(pid, libc::SIGKILL);
    if !exited {
        let _ = child.kill().await;
    }
}

/// If the `run_child` future is dropped mid-run (runtime shutdown, task abort), `kill_on_drop`
/// only kills the leader; this kills the whole group.
struct GroupGuard {
    pid: Option<u32>,
    armed: bool,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed {
            signal_group(self.pid, libc::SIGKILL);
        }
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
        let mut guard = GroupGuard { pid, armed: true };
        log.set_pgid(pid);
        let out = child
            .stdout
            .take()
            .map(|s| tokio::spawn(pump(s, log.clone(), 1)));
        let err = child
            .stderr
            .take()
            .map(|s| tokio::spawn(pump(s, log.clone(), 2)));
        let cancelled = async {
            // A dropped sender is not a cancel request.
            if cancel.wait_for(|c| *c).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let outcome = tokio::select! {
            r = child.wait() => match r {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    ChildOutcome::Exited { code: status.code(), signal: status.signal() }
                }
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
        // Whatever ended the leader, nothing else from this group may outlive the step (or keep
        // our pipes open). While a member lives the pgid cannot be reused, so this is safe; an
        // empty group just returns ESRCH. After this, never signal that pgid again.
        signal_group(pid, libc::SIGKILL);
        guard.armed = false;
        log.set_pgid(None);
        // Drain what is buffered, then abort: a lingering writer must not keep a pump alive.
        for mut task in [out, err].into_iter().flatten() {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        outcome
    }

    async fn probe(&self) -> CumetalSetupStatus {
        system_setup_status().await
    }
}

#[cfg(test)]
mod tests;
