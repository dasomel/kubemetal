use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::services::cumetal::{CumetalState, MetalToolchain};

const XCODE_DEV: &str = "/Applications/Xcode.app/Contents/Developer";
const CLT: &str = "/Library/Developer/CommandLineTools";

fn probe(toolchain: bool, cli: bool) -> CumetalStatus {
    CumetalStatus {
        state: CumetalState::Unavailable,
        reason: Some("x".into()),
        metal_toolchain: MetalToolchain {
            metal: toolchain.then(|| "/x/metal".to_string()),
            metallib: toolchain.then(|| "/x/metallib".to_string()),
            metal_error: (!toolchain).then(|| "xcrun --find metal failed".to_string()),
            metallib_error: (!toolchain).then(|| "xcrun --find metallib failed".to_string()),
        },
        cumetal_path: cli.then(|| "/opt/homebrew/bin/cumetal".to_string()),
        cumetal_error: (!cli).then(|| "could not find executable 'cumetal'".to_string()),
        cumetalc_path: cli.then(|| "/opt/homebrew/bin/cumetalc".to_string()),
        cumetalc_error: (!cli).then(|| "could not find executable 'cumetalc'".to_string()),
        version: None,
        version_error: None,
        doctor: None,
        doctor_error: None,
        developer_dir: None,
    }
}

fn xcode(present: bool) -> XcodeDetection {
    choose_xcode(Ok(CLT.into()), None, |p| {
        present && p == Path::new(XCODE_DEV)
    })
}

fn launched() -> FirstLaunchCheck {
    FirstLaunchCheck {
        state: FirstLaunchState::Ok,
        exit_code: Some(0),
        detail: None,
    }
}

fn not_applicable() -> FirstLaunchCheck {
    FirstLaunchCheck {
        state: FirstLaunchState::NotApplicable,
        exit_code: None,
        detail: None,
    }
}

fn brew_ok() -> Result<String, String> {
    Ok("/opt/homebrew/bin/brew".into())
}

fn states(steps: &[SetupStepStatus]) -> Vec<SetupStepState> {
    steps.iter().map(|s| s.state).collect()
}

// --- Xcode detection -----------------------------------------------------------------------

#[test]
fn xcode_found_while_clt_selected_gets_developer_dir_override() {
    let x = xcode(true);
    assert_eq!(x.app_path.as_deref(), Some("/Applications/Xcode.app"));
    assert_eq!(x.developer_dir.as_deref(), Some(XCODE_DEV));
    assert_eq!(x.developer_dir_override.as_deref(), Some(XCODE_DEV));
    assert_eq!(x.selected_developer_dir.as_deref(), Some(CLT));
}

#[test]
fn selected_xcode_is_preferred_and_needs_no_override() {
    let beta = "/Applications/Xcode-beta.app/Contents/Developer";
    let x = choose_xcode(Ok(beta.into()), None, |_| true);
    assert_eq!(x.app_path.as_deref(), Some("/Applications/Xcode-beta.app"));
    assert_eq!(
        x.developer_dir_override, None,
        "selected Xcode is inherited, not overridden"
    );
}

#[test]
fn beta_is_the_fallback_candidate() {
    let beta = "/Applications/Xcode-beta.app/Contents/Developer";
    let x = choose_xcode(Ok(CLT.into()), None, |p| p == Path::new(beta));
    assert_eq!(x.developer_dir_override.as_deref(), Some(beta));
}

#[test]
fn no_xcode_means_no_override_and_selection_error_is_kept() {
    let x = choose_xcode(Err("xcode-select -p failed".into()), None, |_| false);
    assert_eq!(x.app_path, None);
    assert_eq!(x.developer_dir_override, None);
    assert_eq!(x.selected_error.as_deref(), Some("xcode-select -p failed"));
}

#[test]
fn inherited_developer_dir_pointing_at_xcode_is_honored() {
    let custom = "/Users/me/Apps/Xcode-26.app/Contents/Developer";
    let x = choose_xcode(Ok(CLT.into()), Some(custom.into()), |_| true);
    assert_eq!(x.app_path.as_deref(), Some("/Users/me/Apps/Xcode-26.app"));
    assert_eq!(x.developer_dir_override, None);
}

#[test]
fn first_launch_exit_codes_map_without_interpretation() {
    assert_eq!(
        first_launch_from(RunOutcome::Finished {
            success: true,
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new()
        })
        .state,
        FirstLaunchState::Ok
    );
    let pending = first_launch_from(RunOutcome::Finished {
        success: false,
        exit_code: Some(69),
        stdout: String::new(),
        stderr: "You have not agreed to the Xcode license agreements.".into(),
    });
    assert_eq!(pending.state, FirstLaunchState::NeedsAttention);
    assert_eq!(pending.exit_code, Some(69));
    assert!(pending.detail.unwrap().contains("license"));
    assert_eq!(
        first_launch_from(RunOutcome::SpawnFailed("no".into())).state,
        FirstLaunchState::Unknown
    );
    assert_eq!(
        first_launch_from(RunOutcome::TimedOut).state,
        FirstLaunchState::Unknown
    );
}

// --- Step derivation -----------------------------------------------------------------------

#[test]
fn no_xcode_blocks_everything_after_it() {
    let steps = derive_steps(
        &xcode(false),
        &not_applicable(),
        &brew_ok(),
        &probe(false, false),
    );
    use SetupStepState::*;
    assert_eq!(states(&steps), vec![Pending, Blocked, Blocked]);
}

#[test]
fn xcode_without_toolchain_makes_toolchain_actionable() {
    let steps = derive_steps(&xcode(true), &launched(), &brew_ok(), &probe(false, false));
    use SetupStepState::*;
    assert_eq!(states(&steps), vec![Done, Pending, Blocked]);
    assert_eq!(
        steps[1].detail.as_deref(),
        Some("xcrun --find metal failed")
    );
}

#[test]
fn toolchain_without_cli_makes_cli_actionable() {
    let steps = derive_steps(&xcode(true), &launched(), &brew_ok(), &probe(true, false));
    use SetupStepState::*;
    assert_eq!(states(&steps), vec![Done, Done, Pending]);
}

#[test]
fn everything_present_is_all_done() {
    let steps = derive_steps(&xcode(true), &launched(), &brew_ok(), &probe(true, true));
    assert!(steps.iter().all(|s| s.state == SetupStepState::Done));
}

#[test]
fn missing_brew_is_manual_not_a_button() {
    let steps = derive_steps(
        &xcode(true),
        &launched(),
        &Err("no brew".into()),
        &probe(true, false),
    );
    assert_eq!(steps[2].state, SetupStepState::Manual);
    assert_eq!(steps[2].detail.as_deref(), Some("no brew"));
}

#[test]
fn unlaunched_xcode_is_attention_but_does_not_block_the_toolchain_probe() {
    let fl = FirstLaunchCheck {
        state: FirstLaunchState::NeedsAttention,
        exit_code: Some(1),
        detail: Some("first launch".into()),
    };
    let steps = derive_steps(&xcode(true), &fl, &brew_ok(), &probe(false, false));
    assert_eq!(steps[0].state, SetupStepState::Attention);
    assert_eq!(steps[1].state, SetupStepState::Pending);
}

#[test]
fn cli_installed_by_other_means_is_done_even_without_toolchain() {
    // Derived from probes, never assumed: the CLI exists, so the step is done.
    let steps = derive_steps(
        &xcode(false),
        &not_applicable(),
        &brew_ok(),
        &probe(false, true),
    );
    use SetupStepState::*;
    assert_eq!(states(&steps), vec![Pending, Blocked, Done]);
}

// --- Allowlist + environment ---------------------------------------------------------------

#[test]
fn allowlisted_argv_is_exact() {
    let argv = |step| {
        plan(step)
            .iter()
            .map(|c| {
                std::iter::once(c.program)
                    .chain(c.args.iter().copied())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        argv(SetupStep::MetalToolchain),
        vec![vec!["xcodebuild", "-downloadComponent", "MetalToolchain"]]
    );
    assert_eq!(
        argv(SetupStep::CumetalCli),
        vec![
            vec!["brew", "tap", "lulzx/tap"],
            vec!["brew", "trust", "--formula", "lulzx/tap/cumetal"],
            vec!["brew", "install", "lulzx/tap/cumetal"],
        ]
    );
    for step in [SetupStep::MetalToolchain, SetupStep::CumetalCli] {
        for c in plan(step) {
            assert!(!c.program.contains("sudo") && !c.args.iter().any(|a| a.contains("sudo")));
            assert!(!c.args.contains(&"-s"), "never xcode-select -s");
        }
    }
}

#[test]
fn manual_commands_mirror_the_allowlist_with_the_same_env() {
    let m = manual_commands(Some(XCODE_DEV));
    assert_eq!(
        m.metal_toolchain,
        vec![format!(
            "DEVELOPER_DIR={XCODE_DEV} xcodebuild -downloadComponent MetalToolchain"
        )]
    );
    assert_eq!(m.cumetal_cli.len(), 3);
    assert_eq!(
        m.cumetal_cli[2],
        format!("DEVELOPER_DIR={XCODE_DEV} brew install lulzx/tap/cumetal")
    );
    let plain = manual_commands(None);
    assert_eq!(
        plain.cumetal_cli[1],
        "brew trust --formula lulzx/tap/cumetal"
    );
    assert!(plain.homebrew[0].contains("Homebrew/install/HEAD/install.sh"));
}

#[test]
fn setup_step_enum_is_the_only_frontend_input() {
    let step: SetupStep = serde_json::from_str("\"metal_toolchain\"").unwrap();
    assert_eq!(step, SetupStep::MetalToolchain);
    let step: SetupStep = serde_json::from_str("\"cumetal_cli\"").unwrap();
    assert_eq!(step, SetupStep::CumetalCli);
    assert!(serde_json::from_str::<SetupStep>("\"brew install evil\"").is_err());
}

fn envs(cmd: &tokio::process::Command) -> Vec<(String, Option<String>)> {
    cmd.as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

#[test]
fn developer_dir_reaches_setup_children_only_when_overriding() {
    let with = child_spec(
        &plan(SetupStep::MetalToolchain)[0],
        Some(XCODE_DEV),
        Duration::from_secs(1),
    );
    assert_eq!(
        with.env,
        vec![("DEVELOPER_DIR".to_string(), XCODE_DEV.to_string())]
    );
    // xcodebuild is /usr/bin/xcodebuild on every Mac, so the real Command can be built (not run).
    let cmd = SystemSetupRunner::command(&with).expect("xcodebuild resolves");
    assert!(envs(&cmd).contains(&("DEVELOPER_DIR".into(), Some(XCODE_DEV.into()))));
    let args: Vec<_> = cmd
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, vec!["-downloadComponent", "MetalToolchain"]);

    let without = child_spec(
        &plan(SetupStep::MetalToolchain)[0],
        None,
        Duration::from_secs(1),
    );
    assert!(without.env.is_empty());
    let cmd = SystemSetupRunner::command(&without).unwrap();
    assert!(!envs(&cmd).iter().any(|(k, _)| k == "DEVELOPER_DIR"));
}

#[test]
fn developer_dir_reaches_probe_and_smoke_children() {
    let runner = SystemRunner::with_developer_dir(Some(XCODE_DEV.into()));
    let cmd = runner.command("xcrun", &["--find", "metal"]).unwrap();
    assert!(envs(&cmd).contains(&("DEVELOPER_DIR".into(), Some(XCODE_DEV.into()))));
    let cmd = SystemRunner::default()
        .command("xcrun", &["--find", "metal"])
        .unwrap();
    assert!(!envs(&cmd).iter().any(|(k, _)| k == "DEVELOPER_DIR"));

    use crate::services::cumetal::harness::{StepSpec, SystemStepRunner};
    let spec = StepSpec {
        program: "/usr/bin/xcrun".into(),
        args: vec!["clang++".into()],
        cwd: std::env::temp_dir(),
        path_prefix: None,
        env: Vec::new(),
        timeout: Duration::from_secs(1),
    };
    let cmd = SystemStepRunner {
        developer_dir: Some(XCODE_DEV.into()),
    }
    .command(&spec);
    assert!(envs(&cmd).contains(&("DEVELOPER_DIR".into(), Some(XCODE_DEV.into()))));
}

// --- Jobs ----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Script {
    Exit(i32),
    SpawnFail,
    /// Emit `n` lines then exit 0.
    Lines(usize),
    /// Block until cancelled.
    Hang,
}

#[derive(Clone)]
struct StubRunner {
    script: Arc<Mutex<VecDeque<Script>>>,
    probes: Arc<Mutex<VecDeque<CumetalSetupStatus>>>,
    calls: Arc<Mutex<Vec<ChildSpec>>>,
}

impl StubRunner {
    fn new(script: Vec<Script>, probes: Vec<CumetalSetupStatus>) -> Self {
        Self {
            script: Arc::new(Mutex::new(script.into())),
            probes: Arc::new(Mutex::new(probes.into())),
            calls: Arc::default(),
        }
    }
}

impl SetupRunner for StubRunner {
    async fn run_child(
        &self,
        spec: ChildSpec,
        log: JobLog,
        mut cancel: watch::Receiver<bool>,
    ) -> ChildOutcome {
        self.calls.lock().unwrap().push(spec);
        let next = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Script::Exit(0));
        match next {
            Script::Exit(code) => ChildOutcome::Exited(Some(code)),
            Script::SpawnFail => {
                ChildOutcome::SpawnFailed("could not find executable 'brew'".into())
            }
            Script::Lines(n) => {
                for i in 0..n {
                    log.push(&format!("line {i}"));
                }
                ChildOutcome::Exited(Some(0))
            }
            Script::Hang => {
                let _ = cancel.wait_for(|c| *c).await;
                ChildOutcome::Cancelled
            }
        }
    }

    async fn probe(&self) -> CumetalSetupStatus {
        let mut probes = self.probes.lock().unwrap();
        if probes.len() > 1 {
            probes.pop_front().unwrap()
        } else {
            probes.front().cloned().unwrap()
        }
    }
}

fn status(xcode_present: bool, toolchain: bool, cli: bool) -> CumetalSetupStatus {
    let fl = if xcode_present {
        launched()
    } else {
        not_applicable()
    };
    assemble_status(xcode(xcode_present), fl, brew_ok(), probe(toolchain, cli))
}

async fn wait_done(state: &CumetalSetupState) -> SetupJob {
    for _ in 0..500 {
        if let Some(job) = state.current_job().unwrap() {
            if job.state != SetupJobState::Running && !state.busy.load(Ordering::SeqCst) {
                return job;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("job did not finish");
}

#[tokio::test]
async fn success_is_claimed_only_when_the_reprobe_confirms() {
    // Exit 0 but the toolchain is still missing afterwards → not_verified.
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![Script::Exit(0)],
        vec![status(true, false, false), status(true, false, false)],
    );
    state
        .start(runner, SetupStep::MetalToolchain)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::NotVerified);
    assert_eq!(job.exit_code, Some(0));
    assert_eq!(job.step_satisfied, Some(false));

    // Same exit, re-probe shows metal/metallib → verified.
    let runner = StubRunner::new(
        vec![Script::Exit(0)],
        vec![status(true, false, false), status(true, true, false)],
    );
    state
        .start(runner.clone(), SetupStep::MetalToolchain)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::Verified);
    assert_eq!(job.step_satisfied, Some(true));
    assert!(job.final_status.is_some());
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, "xcodebuild");
    assert_eq!(
        calls[0].env,
        vec![("DEVELOPER_DIR".to_string(), XCODE_DEV.to_string())]
    );
}

#[tokio::test]
async fn cli_step_runs_tap_trust_install_in_order_with_developer_dir() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![],
        vec![status(true, true, false), status(true, true, true)],
    );
    state
        .start(runner.clone(), SetupStep::CumetalCli)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::Verified);
    let calls = runner.calls.lock().unwrap();
    let argv: Vec<_> = calls
        .iter()
        .map(|c| format!("{} {}", c.program, c.args.join(" ")))
        .collect();
    assert_eq!(
        argv,
        vec![
            "brew tap lulzx/tap",
            "brew trust --formula lulzx/tap/cumetal",
            "brew install lulzx/tap/cumetal"
        ]
    );
    assert!(calls.iter().all(|c| c.env == child_env(Some(XCODE_DEV))));
}

#[tokio::test]
async fn a_failed_command_stops_the_plan_and_keeps_its_output() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![Script::Exit(0), Script::Exit(1)],
        vec![status(true, true, false)],
    );
    state
        .start(runner.clone(), SetupStep::CumetalCli)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::NotVerified);
    assert_eq!(job.exit_code, Some(1));
    assert!(job.error.as_deref().unwrap().contains("brew trust"));
    assert_eq!(
        runner.calls.lock().unwrap().len(),
        2,
        "install must not run after trust failed"
    );

    let runner = StubRunner::new(vec![Script::SpawnFail], vec![status(true, true, false)]);
    state.start(runner, SetupStep::CumetalCli).await.unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::NotVerified);
    assert!(job.error.unwrap().contains("could not find"));
}

#[tokio::test]
async fn only_one_job_at_a_time_and_cancel_stops_it() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(vec![Script::Hang], vec![status(true, false, false)]);
    state
        .start(runner.clone(), SetupStep::MetalToolchain)
        .await
        .unwrap();
    let err = state
        .start(runner.clone(), SetupStep::MetalToolchain)
        .await
        .unwrap_err();
    assert_eq!(err, ALREADY_RUNNING);
    let err = state
        .start(runner, SetupStep::CumetalCli)
        .await
        .unwrap_err();
    assert_eq!(err, ALREADY_RUNNING);

    // Give the job a moment to reach the hanging child, then cancel.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(state.cancel().unwrap());
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::Cancelled);
    assert!(!state.cancel().unwrap(), "nothing left to cancel");
}

#[tokio::test]
async fn backend_refuses_steps_that_are_not_pending() {
    let state = CumetalSetupState::default();
    // No Xcode → toolchain blocked.
    let err = state
        .start(
            StubRunner::new(vec![], vec![status(false, false, false)]),
            SetupStep::MetalToolchain,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Blocked"), "{err}");
    // Toolchain missing → CLI blocked.
    let err = state
        .start(
            StubRunner::new(vec![], vec![status(true, false, false)]),
            SetupStep::CumetalCli,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Blocked"), "{err}");
    // Already done → refused, nothing spawned.
    let runner = StubRunner::new(vec![], vec![status(true, true, true)]);
    let err = state
        .start(runner.clone(), SetupStep::CumetalCli)
        .await
        .unwrap_err();
    assert!(err.contains("Done"), "{err}");
    assert!(runner.calls.lock().unwrap().is_empty());
    // Homebrew missing → manual, refused.
    let manual = assemble_status(
        xcode(true),
        launched(),
        Err("no brew".into()),
        probe(true, false),
    );
    let err = state
        .start(StubRunner::new(vec![], vec![manual]), SetupStep::CumetalCli)
        .await
        .unwrap_err();
    assert!(err.contains("Manual"), "{err}");
    // A refusal releases the slot.
    assert!(state.current_job().unwrap().is_none());
    assert!(!state.busy.load(Ordering::SeqCst));
}

#[tokio::test]
async fn output_is_bounded_to_the_last_lines() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![Script::Lines(MAX_LINES + 50)],
        vec![status(true, false, false), status(true, true, false)],
    );
    state
        .start(runner, SetupStep::MetalToolchain)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.lines.len(), MAX_LINES);
    assert!(job.dropped_lines >= 50);
    assert_eq!(job.lines.back().unwrap(), "Re-checking CuMetal status…");
    assert!(job
        .lines
        .iter()
        .any(|l| l == &format!("line {}", MAX_LINES + 49)));
}

#[test]
fn long_lines_are_capped() {
    let mut job = SetupJob::new(1, SetupStep::CumetalCli);
    job.push_line(&"é".repeat(MAX_LINE_BYTES));
    assert!(job.lines[0].len() <= MAX_LINE_BYTES + '…'.len_utf8());
    assert!(job.lines[0].ends_with('…'));
}

/// Real spawn of a harmless allowlisted-shaped child is not possible without brew/xcodebuild
/// actually running, so the cancel path of `SystemSetupRunner` is exercised with `sleep`
/// through the same `run_child` (process group + SIGTERM).
#[tokio::test]
async fn system_runner_cancel_kills_the_process_group() {
    let spec = ChildSpec {
        program: "sleep".into(),
        args: vec!["30".into()],
        env: Vec::new(),
        timeout: Duration::from_secs(60),
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let (tx, rx) = watch::channel(false);
    let started = std::time::Instant::now();
    let run = tokio::spawn(SystemSetupRunner.run_child(spec, JobLog(job), rx));
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(true).unwrap();
    let outcome = run.await.unwrap();
    assert!(matches!(outcome, ChildOutcome::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn system_runner_streams_output_lines() {
    let spec = ChildSpec {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            "printf 'a\\nb\\rc\\n'; echo err >&2; exit 3".into(),
        ],
        env: Vec::new(),
        timeout: Duration::from_secs(10),
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let (_tx, rx) = watch::channel(false);
    let outcome = SystemSetupRunner
        .run_child(spec, JobLog(job.clone()), rx)
        .await;
    assert!(matches!(outcome, ChildOutcome::Exited(Some(3))));
    let lines: Vec<_> = job
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .lines
        .iter()
        .cloned()
        .collect();
    assert!(lines.contains(&"a".to_string()));
    assert!(
        lines.contains(&"c".to_string()),
        "\\r progress keeps the latest segment: {lines:?}"
    );
    assert!(lines.contains(&"err".to_string()));
}

/// Read-only on the host (xcode-select -p, xcrun --find, path lookups; xcodebuild only when an
/// Xcode.app exists). Never starts a setup job.
#[tokio::test]
#[ignore = "opt-in live read-only probe of this host's CuMetal setup state; run with --ignored"]
async fn live_setup_status_is_derived_from_this_host() {
    let s = system_setup_status().await;
    eprintln!("{}", serde_json::to_string_pretty(&s).unwrap());
    assert_eq!(s.steps.len(), 3);
    if s.xcode.app_path.is_none() {
        assert_eq!(s.step(SetupStepId::Xcode).state, SetupStepState::Pending);
        assert_ne!(
            s.step(SetupStepId::MetalToolchain).state,
            SetupStepState::Pending
        );
    }
    assert_eq!(s.probe.developer_dir, s.xcode.developer_dir_override);
}
