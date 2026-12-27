use crate::test_wait::{eventually, without_timers, GroupKill, HANG_LIMIT};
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

/// Xcode installed AND selected (`xcode-select -s` done): no override, Homebrew sees it too.
fn xcode_selected() -> XcodeDetection {
    choose_xcode(Ok(XCODE_DEV.into()), None, |p| p == Path::new(XCODE_DEV))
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
    // Set explicitly, so what the panel reports is what children get.
    assert_eq!(x.developer_dir_override.as_deref(), Some(custom));
    assert!(!x.clear_inherited_developer_dir);
    // Homebrew drops the inherited value and sees the CLT selection.
    assert!(x.homebrew_selection_mismatch);
}

#[test]
fn rejected_inherited_developer_dir_is_cleared_or_replaced_for_children() {
    // Inherited CLT path, no Xcode: children must not keep it silently.
    let x = choose_xcode(Ok(CLT.into()), Some(CLT.into()), |_| false);
    assert_eq!(x.inherited_developer_dir.as_deref(), Some(CLT));
    assert_eq!(x.developer_dir_override, None);
    assert!(x.clear_inherited_developer_dir);
    let env = DeveloperDirEnv::from_xcode(&x);
    let cmd = SystemRunner::with_developer_dir(env.clone())
        .command("xcrun", &["--find", "metal"])
        .unwrap();
    assert!(
        envs(&cmd).contains(&("DEVELOPER_DIR".into(), None)),
        "removed for the child"
    );
    let spec = child_spec(
        &plan(SetupStep::MetalToolchain)[0],
        &env,
        Duration::from_secs(1),
    );
    assert_eq!(spec.env_remove, vec!["DEVELOPER_DIR".to_string()]);

    // Inherited CLT path, selected Xcode: cleared so children use the selection.
    let x = choose_xcode(Ok(XCODE_DEV.into()), Some(CLT.into()), |p| {
        p == Path::new(XCODE_DEV)
    });
    assert!(x.clear_inherited_developer_dir && x.developer_dir_override.is_none());
    assert!(!x.homebrew_selection_mismatch);

    // Inherited CLT path, Xcode only as a candidate: replaced by an explicit override.
    let x = choose_xcode(Ok(CLT.into()), Some(CLT.into()), |p| {
        p == Path::new(XCODE_DEV)
    });
    assert_eq!(x.developer_dir_override.as_deref(), Some(XCODE_DEV));
    assert!(!x.clear_inherited_developer_dir);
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
    let steps = derive_steps(
        &xcode_selected(),
        &launched(),
        &brew_ok(),
        &probe(true, false),
    );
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
        &xcode_selected(),
        &launched(),
        &Err("no brew".into()),
        &probe(true, false),
    );
    assert_eq!(steps[2].state, SetupStepState::Manual);
    assert_eq!(steps[2].detail.as_deref(), Some("no brew"));
}

#[test]
fn unlaunched_xcode_blocks_the_toolchain_step_but_unknown_does_not() {
    let fl = FirstLaunchCheck {
        state: FirstLaunchState::NeedsAttention,
        exit_code: Some(1),
        detail: Some("first launch".into()),
    };
    let steps = derive_steps(&xcode(true), &fl, &brew_ok(), &probe(false, false));
    assert_eq!(steps[0].state, SetupStepState::Attention);
    assert_eq!(steps[1].state, SetupStepState::Blocked);
    // A toolchain that is already there stays done (probe-derived).
    let steps = derive_steps(&xcode(true), &fl, &brew_ok(), &probe(true, false));
    assert_eq!(steps[1].state, SetupStepState::Done);
    // The check could not run: nothing is known, so it does not block.
    let unknown = FirstLaunchCheck {
        state: FirstLaunchState::Unknown,
        exit_code: None,
        detail: Some("spawn failed".into()),
    };
    let steps = derive_steps(&xcode(true), &unknown, &brew_ok(), &probe(false, false));
    assert_eq!(steps[0].state, SetupStepState::Attention);
    assert_eq!(steps[1].state, SetupStepState::Pending);
}

#[test]
fn developer_dir_override_keeps_the_brew_step_off_and_shows_xcode_select() {
    // B1: Xcode found, CLT selected → probes see the toolchain via DEVELOPER_DIR, but Homebrew
    // strips it, so the formula would odie after installing llvm. Not a button.
    let x = xcode(true);
    assert!(x.homebrew_selection_mismatch);
    let steps = derive_steps(&x, &launched(), &brew_ok(), &probe(true, false));
    assert_eq!(steps[1].state, SetupStepState::Done);
    assert_eq!(steps[2].state, SetupStepState::Attention);
    let detail = steps[2].detail.as_deref().unwrap();
    assert!(
        detail.contains("Homebrew ignores DEVELOPER_DIR") && detail.contains(CLT),
        "{detail}"
    );
    let m = manual_commands(&x);
    assert_eq!(
        m.xcode_select,
        vec![format!("sudo xcode-select -s {XCODE_DEV}")]
    );
    assert!(m.cumetal_cli.iter().all(|l| !l.contains("DEVELOPER_DIR")));
    // Even with brew missing, the selection problem comes first (installing brew would not help).
    let steps = derive_steps(&x, &launched(), &Err("no brew".into()), &probe(true, false));
    assert_eq!(steps[2].state, SetupStepState::Attention);
    // After the user switches the selection the override disappears and the step is a button.
    let sel = xcode_selected();
    assert!(!sel.homebrew_selection_mismatch && sel.developer_dir_override.is_none());
    assert!(manual_commands(&sel).xcode_select.is_empty());
    let steps = derive_steps(&sel, &launched(), &brew_ok(), &probe(true, false));
    assert_eq!(steps[2].state, SetupStepState::Pending);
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
    let m = manual_commands(&xcode(true));
    assert_eq!(
        m.metal_toolchain,
        vec![format!(
            "DEVELOPER_DIR={XCODE_DEV} xcodebuild -downloadComponent MetalToolchain"
        )]
    );
    // Homebrew strips DEVELOPER_DIR: the brew lines never carry it.
    assert_eq!(
        m.cumetal_cli,
        vec![
            "brew tap lulzx/tap",
            "brew trust --formula lulzx/tap/cumetal",
            "brew install lulzx/tap/cumetal"
        ]
    );
    let plain = manual_commands(&xcode_selected());
    assert_eq!(
        plain.metal_toolchain,
        vec!["xcodebuild -downloadComponent MetalToolchain"]
    );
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
    let set = DeveloperDirEnv {
        set: Some(XCODE_DEV.into()),
        clear: false,
    };
    // The toolchain step is a direct xcodebuild child (never run under brew) and gets the
    // override; the brew step gets none.
    assert_eq!(step_env(SetupStep::MetalToolchain, &xcode(true)), set);
    assert_eq!(
        step_env(SetupStep::CumetalCli, &xcode(true)),
        DeveloperDirEnv::default()
    );
    assert_eq!(plan(SetupStep::MetalToolchain)[0].program, "xcodebuild");
    let with = child_spec(
        &plan(SetupStep::MetalToolchain)[0],
        &set,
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
        &DeveloperDirEnv::default(),
        Duration::from_secs(1),
    );
    assert!(without.env.is_empty() && without.env_remove.is_empty());
    let cmd = SystemSetupRunner::command(&without).unwrap();
    assert!(!envs(&cmd).iter().any(|(k, _)| k == "DEVELOPER_DIR"));
}

#[test]
fn developer_dir_reaches_probe_and_smoke_children() {
    let set = DeveloperDirEnv {
        set: Some(XCODE_DEV.into()),
        clear: false,
    };
    let runner = SystemRunner::with_developer_dir(set.clone());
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
    let cmd = SystemStepRunner { developer_dir: set }.command(&spec);
    assert!(envs(&cmd).contains(&("DEVELOPER_DIR".into(), Some(XCODE_DEV.into()))));
}

// --- Jobs ----------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Script {
    Exit(i32),
    Signal(i32),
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
    /// Makes the first probe slow, to cancel inside the pre-start window.
    slow_first_probe: Arc<std::sync::atomic::AtomicBool>,
}

impl StubRunner {
    fn new(script: Vec<Script>, probes: Vec<CumetalSetupStatus>) -> Self {
        Self {
            script: Arc::new(Mutex::new(script.into())),
            probes: Arc::new(Mutex::new(probes.into())),
            calls: Arc::default(),
            slow_first_probe: Arc::default(),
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
            Script::Exit(code) => ChildOutcome::Exited {
                code: Some(code),
                signal: None,
            },
            Script::Signal(sig) => ChildOutcome::Exited {
                code: None,
                signal: Some(sig),
            },
            Script::SpawnFail => {
                ChildOutcome::SpawnFailed("could not find executable 'brew'".into())
            }
            Script::Lines(n) => {
                for i in 0..n {
                    log.push(&format!("line {i}"));
                }
                ChildOutcome::Exited {
                    code: Some(0),
                    signal: None,
                }
            }
            Script::Hang => {
                let _ = cancel.wait_for(|c| *c).await;
                ChildOutcome::Cancelled
            }
        }
    }

    async fn probe(&self) -> CumetalSetupStatus {
        if self.slow_first_probe.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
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

/// Xcode installed and selected — the only shape in which the brew step is offered.
fn status_sel(toolchain: bool, cli: bool) -> CumetalSetupStatus {
    assemble_status(
        xcode_selected(),
        launched(),
        brew_ok(),
        probe(toolchain, cli),
    )
}

async fn wait_done(state: &CumetalSetupState) -> SetupJob {
    eventually("job did not finish", || {
        let job = state.current_job().unwrap()?;
        (job.state != SetupJobState::Running && !state.busy.load(Ordering::SeqCst)).then_some(job)
    })
    .await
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
async fn cli_step_runs_tap_trust_install_in_order_without_developer_dir() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![],
        vec![status_sel(true, false), status_sel(true, true)],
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
    assert!(calls
        .iter()
        .all(|c| c.env.is_empty() && c.env_remove.is_empty()));
}

#[tokio::test]
async fn backend_refuses_the_brew_step_under_a_developer_dir_override() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(vec![], vec![status(true, true, false)]);
    let err = state
        .start(runner.clone(), SetupStep::CumetalCli)
        .await
        .unwrap_err();
    assert!(
        err.contains("Attention") && err.contains("xcode-select -s"),
        "{err}"
    );
    assert!(runner.calls.lock().unwrap().is_empty(), "brew must not run");
}

#[tokio::test(start_paused = true)]
async fn cancel_during_the_pre_start_probe_prevents_the_job() {
    let state = Arc::new(CumetalSetupState::default());
    let runner = StubRunner::new(vec![], vec![status(true, false, false)]);
    runner.slow_first_probe.store(true, Ordering::SeqCst);
    let (st, r) = (state.clone(), runner.clone());
    let start = tokio::spawn(async move { st.start(r, SetupStep::MetalToolchain).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        state.cancel().unwrap(),
        "busy during the re-probe: the cancel is accepted"
    );
    assert_eq!(start.await.unwrap().unwrap_err(), CANCELLED_BEFORE_START);
    assert!(runner.calls.lock().unwrap().is_empty(), "nothing ran");
    assert!(state.current_job().unwrap().is_none());
    // The flag does not leak into the next start.
    state
        .start(runner, SetupStep::MetalToolchain)
        .await
        .unwrap();
    assert_eq!(wait_done(&state).await.state, SetupJobState::NotVerified);
}

#[tokio::test]
async fn a_signal_is_reported_as_a_signal() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(vec![Script::Signal(9)], vec![status(true, false, false)]);
    state
        .start(runner, SetupStep::MetalToolchain)
        .await
        .unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.exit_code, None);
    assert_eq!(job.signal, Some(9));
    let error = job.error.unwrap();
    assert!(
        error.contains("terminated by signal 9") && !error.contains("None"),
        "{error}"
    );
}

#[tokio::test]
async fn a_failed_command_stops_the_plan_and_keeps_its_output() {
    let state = CumetalSetupState::default();
    let runner = StubRunner::new(
        vec![Script::Exit(0), Script::Exit(1)],
        vec![status_sel(true, false)],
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

    let runner = StubRunner::new(vec![Script::SpawnFail], vec![status_sel(true, false)]);
    state.start(runner, SetupStep::CumetalCli).await.unwrap();
    let job = wait_done(&state).await;
    assert_eq!(job.state, SetupJobState::NotVerified);
    assert!(job.error.unwrap().contains("could not find"));
}

#[tokio::test(start_paused = true)]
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
        xcode_selected(),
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
        args: vec!["300".into()],
        env: Vec::new(),
        env_remove: Vec::new(),
        timeout: Duration::from_secs(600),
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let (tx, rx) = watch::channel(false);
    let run = tokio::spawn(SystemSetupRunner.run_child(spec, JobLog(job.clone()), rx));
    eventually("child started", || {
        job.lock().unwrap().as_ref().unwrap().pgid
    })
    .await;
    tx.send(true).unwrap();
    // SIGTERM alone ends `sleep`, so the cancel needs neither the grace before SIGKILL nor the
    // child's own exit.
    let outcome = without_timers("cancelled by SIGTERM", run).await.unwrap();
    assert!(matches!(outcome, ChildOutcome::Cancelled));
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
        env_remove: Vec::new(),
        timeout: HANG_LIMIT,
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let (_tx, rx) = watch::channel(false);
    let outcome = SystemSetupRunner
        .run_child(spec, JobLog(job.clone()), rx)
        .await;
    assert!(matches!(
        outcome,
        ChildOutcome::Exited {
            code: Some(3),
            signal: None
        }
    ));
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
        lines.contains(&"c".to_string()) && !lines.contains(&"b".to_string()),
        "a '\\r' line is replaced by the next one: {lines:?}"
    );
    assert!(lines.contains(&"err".to_string()));
}

fn job_lines(job: &Arc<Mutex<Option<SetupJob>>>) -> Vec<String> {
    job.lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .lines
        .iter()
        .cloned()
        .collect()
}

#[tokio::test]
async fn pump_treats_cr_as_a_break_and_bounds_each_line() {
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    pump(&b"10%\r20%\r30%\r\nnext\n"[..], JobLog(job.clone()), 1).await;
    assert_eq!(
        job_lines(&job),
        vec!["30%", "next"],
        "live progress, one line per bar"
    );

    // 1 MiB with no line break at all: memory stays bounded and the line is marked truncated.
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let blob = vec![b'x'; 1 << 20];
    pump(&blob[..], JobLog(job.clone()), 1).await;
    let lines = job_lines(&job);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].len() <= MAX_LINE_BYTES + '…'.len_utf8() && lines[0].ends_with('…'));

    // 1 MiB of '\r'-only progress: one live line, not 100k.
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let progress: Vec<u8> = (0..100_000)
        .flat_map(|i| format!("{}\r", i % 100).into_bytes())
        .collect();
    pump(&progress[..], JobLog(job.clone()), 1).await;
    assert_eq!(job_lines(&job).len(), 1);
}

async fn wait_dead(pid: u32) {
    eventually(&format!("process {pid} ended"), || {
        (!crate::services::process::pid_is_alive(pid)).then_some(())
    })
    .await
}

async fn first_pid(job: &Arc<Mutex<Option<SetupJob>>>) -> u32 {
    eventually("child printed a pid", || {
        job_lines(job).iter().find_map(|l| l.trim().parse().ok())
    })
    .await
}

/// Kills what a failed test would leave of the step's group, which the step names with
/// `echo group $$`.
struct StepGroup(Arc<Mutex<Option<SetupJob>>>);

impl StepGroup {
    fn group(&self) -> Option<u32> {
        let job = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut lines = job.iter().flat_map(|job| job.lines.iter());
        lines.find_map(|l| l.strip_prefix("group ")?.parse().ok())
    }

    /// Once the group is seen gone its number may be reused: stop watching it.
    fn disarm_if_gone(self) {
        if self
            .group()
            .is_some_and(crate::services::process::process_group_is_empty)
        {
            std::mem::forget(self);
        }
    }
}

impl Drop for StepGroup {
    fn drop(&mut self) {
        if let Some(group) = self.group() {
            drop(GroupKill(group));
        }
    }
}

/// Leader exits on SIGTERM but its child ignores TERM: the group still gets SIGKILL.
#[tokio::test]
async fn cancel_kills_grandchildren_even_after_the_leader_exits() {
    let spec = ChildSpec {
        program: "sh".into(),
        args: vec![
            "-c".into(),
            "echo group $$; (trap '' TERM; echo ready; sleep 300) & echo $!; wait".into(),
        ],
        env: Vec::new(),
        env_remove: Vec::new(),
        timeout: Duration::from_secs(600),
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let leftovers = StepGroup(job.clone());
    let (tx, rx) = watch::channel(false);
    let run = tokio::spawn(SystemSetupRunner.run_child(spec, JobLog(job.clone()), rx));
    let grandchild = first_pid(&job).await;
    // Cancelling before the trap is installed would end the grandchild with SIGTERM alone.
    eventually("grandchild ignores TERM", || {
        job_lines(&job).iter().any(|l| l == "ready").then_some(())
    })
    .await;
    tx.send(true).unwrap();
    assert!(matches!(run.await.unwrap(), ChildOutcome::Cancelled));
    wait_dead(grandchild).await;
    leftovers.disarm_if_gone();
}

/// The leader exits normally but a background child keeps the pipe open: the group is killed and
/// the pumps cannot hang the step.
#[tokio::test]
async fn normal_exit_kills_lingering_group_members_and_does_not_hang() {
    let spec = ChildSpec {
        program: "sh".into(),
        args: vec!["-c".into(), "echo group $$; sleep 300 & echo $!".into()],
        env: Vec::new(),
        env_remove: Vec::new(),
        timeout: Duration::from_secs(600),
    };
    let job = Arc::new(Mutex::new(Some(SetupJob::new(1, SetupStep::CumetalCli))));
    let leftovers = StepGroup(job.clone());
    let (_tx, rx) = watch::channel(false);
    let run = SystemSetupRunner.run_child(spec, JobLog(job.clone()), rx);
    // The lingering child holds the pipes. The group is killed before they are drained, so the
    // step ends without the drain limit, which cannot fire here.
    let outcome = without_timers("the lingering child was killed before the drain", run).await;
    assert!(matches!(
        outcome,
        ChildOutcome::Exited { code: Some(0), .. }
    ));
    wait_dead(first_pid(&job).await).await;
    assert!(job.lock().unwrap().as_ref().unwrap().pgid.is_none());
    leftovers.disarm_if_gone();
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
    if s.xcode.homebrew_selection_mismatch {
        assert_ne!(
            s.step(SetupStepId::CumetalCli).state,
            SetupStepState::Pending
        );
    }
}
