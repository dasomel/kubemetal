//! D68: a run ends when its whole process group is empty, not when the wrapper exits.
//! Every test starts its own wrapper and trainer and signals nothing else.
use super::stop_tests::{config, intent, status, tracking, Run};
use super::*;
use crate::commands::guardrails::{guardrail_step, GuardrailStep};

/// Outlives SIGTERM, but records that it received one.
const TRAINER: &str = r#"
import os,signal,sys,time
root=sys.argv[1]
signal.signal(signal.SIGTERM,lambda *a: open(root+'/signaled','w').close())
open(root+'/tmp','w').write(str(os.getpid()))
os.rename(root+'/tmp',root+'/trainer.pid')
for _ in range(3000): time.sleep(.01)
"#;

/// Starts the trainer in its own group and waits; SIGTERM ends the wrapper at once.
const WRAPPER: &str = r#"
import subprocess
root=os.path.dirname(sys.argv[1])
os.makedirs(root+'/lib/mlx_vlm')
open(root+'/lib/mlx_vlm/__init__.py','w').close()
for name in ('/lib/mlx_vlm/train.py','/other.py'):
    with open(root+name,'w') as f: f.write(TRAINER)
subprocess.Popen([sys.executable]+COMMAND,stdout=OUTPUT,stderr=OUTPUT,env=dict(os.environ,PYTHONPATH=root+'/lib'))
while not os.path.exists(root+'/trainer.pid'): time.sleep(.01)
ready()
time.sleep(30)
"#;

pub(super) struct Survivor {
    pub(super) run: Run,
    trainer: u32,
    trainer_start: u64,
}

impl Survivor {
    /// `verifiable`: the trainer has the argv the real wrapper gives it.
    fn start(verifiable: bool) -> Self {
        Self::of(Run::start(&Self::body(verifiable, false)))
    }

    pub(super) fn body(verifiable: bool, holds_pipes: bool) -> String {
        let command = if verifiable {
            "['-u','-m','mlx_vlm.train',root]"
        } else {
            "[root+'/other.py',root]"
        };
        let wrapper = WRAPPER.replace("COMMAND", command);
        let output = if holds_pipes {
            "None"
        } else {
            "subprocess.DEVNULL"
        };
        format!("TRAINER={TRAINER:?}\n{}", wrapper.replace("OUTPUT", output))
    }

    pub(super) fn of(run: Run) -> Self {
        let trainer = std::fs::read_to_string(run.root.join("trainer.pid"))
            .unwrap()
            .parse()
            .unwrap();
        let trainer_start = services::process::process_start_time(trainer).unwrap();
        Self {
            run,
            trainer,
            trainer_start,
        }
    }

    pub(super) fn alive(&self) -> bool {
        services::process::process_still_in_group(self.trainer, self.trainer_start, self.run.pid())
    }

    fn signaled(&self) -> bool {
        self.run.root.join("signaled").exists()
    }

    pub(super) fn end_trainer(&self) {
        if self.alive() {
            unsafe { libc::kill(self.trainer as i32, libc::SIGKILL) };
        }
    }

    fn assert_unfinished(&self, state: &MlxState) {
        assert!(self.alive());
        assert!(claim_training_slot(state, &config()).is_err());
        assert_eq!(guardrail_step(&status(state)), GuardrailStep::Wait);
    }
}

impl Drop for Survivor {
    fn drop(&mut self) {
        self.end_trainer();
    }
}

/// The reader after the output pipes closed.
async fn read_to_end(state: &MlxState, run: &Run) {
    let pid = run.pid();
    let spec = AttemptSpec {
        adapter_name: "d68".into(),
        runtime: "mlx-vlm".into(),
        base_model: "/base".into(),
        iters: 1,
        mlflow_run_id: None,
    };
    let home = run.root.join(".kubemetal");
    std::fs::create_dir_all(&home).unwrap();
    let mut attempt = adapter_staging::create_attempt(&home, &spec).unwrap();
    adapter_staging::mark_running(&mut attempt, pid, Some(1)).unwrap();
    let stopped = state.training_stop.lock().unwrap().clone().unwrap().1;
    let exit = training_staging::wait_for_group_end(state, pid).await;
    let outcome = training_staging::TrainingExit {
        pid,
        exit,
        report: Default::default(),
        stderr: String::new(),
        setup_error: None,
    };
    training_staging::finalize(state, &mut attempt, &stopped, outcome).unwrap();
}

pub(super) async fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Returns at the first terminal status, which must not appear while the trainer lives.
pub(super) async fn terminal_only_without_trainer(state: &MlxState, survivor: &Survivor) {
    until("terminal status", || {
        let now = status(state);
        let ended = guardrail_step(&now) == GuardrailStep::Exit;
        assert!(!ended || !survivor.alive(), "{now} while the trainer lives");
        assert_eq!(ended, claim_would_succeed(state));
        ended
    })
    .await;
}

fn claim_would_succeed(state: &MlxState) -> bool {
    refuse_occupied_training_slot(state.training.lock().unwrap().as_ref()).is_ok()
}

fn stop_error(state: &MlxState) -> Option<String> {
    let slot = state.training.lock().unwrap();
    slot.as_ref().unwrap().stop_error.clone()
}

#[tokio::test]
async fn a_stop_ends_only_after_the_trainer_that_outlived_the_wrapper() {
    let survivor = Survivor::start(true);
    let pid = survivor.run.pid();
    let state = tracking(pid);
    let (stopped, (), ()) = tokio::join!(
        kill_tracked_mlx_process(&state, pid),
        read_to_end(&state, &survivor.run),
        terminal_only_without_trainer(&state, &survivor),
    );
    assert_eq!(stopped, Ok(true));
    assert_eq!(status(&state), "killed");
}

#[tokio::test]
async fn an_unverifiable_trainer_keeps_a_stopped_run_unfinished_until_it_exits() {
    let survivor = Survivor::start(false);
    let pid = survivor.run.pid();
    let state = tracking(pid);
    let stop_and_release = async {
        let error = kill_tracked_mlx_process(&state, pid).await.unwrap_err();
        assert!(error.contains(&format!("(PID {})", survivor.trainer)));
        assert!(!error.contains(&pid.to_string()), "{error}");
        assert!(stop_error(&state).is_some());
        survivor.assert_unfinished(&state);
        survivor.end_trainer();
    };
    tokio::join!(
        stop_and_release,
        read_to_end(&state, &survivor.run),
        terminal_only_without_trainer(&state, &survivor),
    );
    assert_eq!(status(&state), "killed");
    assert_eq!(stop_error(&state), None);
}

#[tokio::test]
async fn a_wrapper_crash_is_an_error_only_after_its_trainer_was_ended() {
    let survivor = Survivor::start(true);
    let state = tracking(survivor.run.pid());
    survivor.run.exit_unreaped();
    tokio::join!(
        read_to_end(&state, &survivor.run),
        terminal_only_without_trainer(&state, &survivor),
    );
    assert_eq!(status(&state), "error");
}

#[tokio::test]
async fn an_unverifiable_trainer_of_a_crashed_wrapper_is_reported_and_never_signaled() {
    let survivor = Survivor::start(false);
    let state = tracking(survivor.run.pid());
    survivor.run.exit_unreaped();
    let observe = async {
        until("visible error", || stop_error(&state).is_some()).await;
        let error = stop_error(&state).unwrap();
        let executable = services::process::executable_name(survivor.trainer).unwrap();
        assert!(error.contains(&format!("{executable} (PID {})", survivor.trainer)));
        assert!(!error.contains(&survivor.run.pid().to_string()), "{error}");
        assert!(!error.contains("other.py"), "arguments leaked: {error}");
        survivor.assert_unfinished(&state);
        assert!(!survivor.signaled(), "an unverifiable process was signaled");
        survivor.end_trainer();
    };
    tokio::join!(
        observe,
        read_to_end(&state, &survivor.run),
        terminal_only_without_trainer(&state, &survivor),
    );
    assert_eq!(status(&state), "error");
    assert_eq!(stop_error(&state), None);
}

/// No reader here: Stop itself must deal with a trainer whose wrapper is already gone.
#[tokio::test]
async fn stop_ends_only_a_verified_trainer_after_the_wrapper_exited() {
    for verifiable in [true, false] {
        let survivor = Survivor::start(verifiable);
        let pid = survivor.run.pid();
        let state = tracking(pid);
        survivor.run.exit_unreaped();
        let result = kill_tracked_mlx_process(&state, pid).await;
        assert_eq!(result.is_ok(), verifiable, "{result:?}");
        assert_eq!(survivor.alive(), !verifiable);
        assert!(intent(&state));
        if verifiable {
            assert_eq!(status(&state), "killed");
        } else {
            assert!(!survivor.signaled(), "an unverifiable process was signaled");
            survivor.assert_unfinished(&state);
        }
    }
}

#[tokio::test]
async fn a_sigstopped_serving_process_is_terminated() {
    let mut run = Run::sleeping();
    let pid = run.pid();
    let state = MlxState::default();
    *state.serving.lock().unwrap() = Some(ServingStatus {
        pid,
        port: 8080,
        model_path: "m".into(),
        adapter_path: None,
        runtime: MlxRuntime::MlxLm,
    });
    unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(true));
    assert!(!run.running(), "Stop succeeded without ending the server");
}

/// The app reads the exit status without consuming it, and tells a stop from an exit.
#[test]
fn child_state_reports_exits_only_and_leaves_the_status_for_wait() {
    let mut run = Run::start(
        "ready()\nwhile not os.path.exists(sys.argv[1]+'.go'): time.sleep(.01)\nos._exit(7)",
    );
    let pid = run.pid();
    unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(matches!(child_state(pid), ChildState::Running), "stopped");
    unsafe { libc::kill(pid as i32, libc::SIGCONT) };
    std::fs::write(run.root.join("ready.go"), "").unwrap();
    let seen = loop {
        if let ChildState::Exited(status) = child_state(pid) {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(seen.code(), Some(7));
    assert_eq!(run.wait(), seen, "the exit status was consumed");
    assert!(matches!(child_state(pid), ChildState::NotOurs));

    use std::os::unix::process::ExitStatusExt;
    let mut run = Run::sleeping();
    run.exit_unreaped();
    let ChildState::Exited(seen) = child_state(run.pid()) else {
        panic!("not exited");
    };
    assert_eq!(seen.signal(), Some(libc::SIGKILL));
    assert_eq!(run.wait(), seen);
}

#[test]
fn a_group_is_empty_only_without_running_or_stopped_members() {
    use crate::services::process::process_group_is_empty;
    let mut survivor = Survivor::start(false);
    let pid = survivor.run.pid();
    assert!(!process_group_is_empty(pid));
    survivor.run.exit_unreaped();
    assert!(!process_group_is_empty(pid), "trainer alone");
    unsafe { libc::kill(survivor.trainer as i32, libc::SIGSTOP) };
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!process_group_is_empty(pid), "stopped trainer");
    survivor.end_trainer();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !process_group_is_empty(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "a zombie counts as alive"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(child_state(pid), ChildState::Exited(_)));
    survivor.run.wait();
    assert!(process_group_is_empty(pid), "reaped");
    assert!(process_group_is_empty(0) && process_group_is_empty(1));
}

/// Nothing survives a normal run: no termination, no error, no "stopping" on the way.
#[tokio::test]
async fn a_normal_exit_is_not_treated_as_a_survivor() {
    let run = Run::start("ready()\nwhile not os.path.exists(sys.argv[1]+'.go'): time.sleep(.01)");
    let state = tracking(run.pid());
    let _nobody_may_terminate = state.training_termination.try_lock().unwrap();
    let release = async { std::fs::write(run.root.join("ready.go"), "").unwrap() };
    let (exit, ()) = tokio::join!(
        training_staging::wait_for_group_end(&state, run.pid()),
        release
    );
    assert!(exit.unwrap().success());
    assert_eq!(status(&state), "running");
}

/// One party ends the group at a time. A slow host can only make this pass, never fail.
#[tokio::test]
async fn the_reader_leaves_survivors_to_a_stop_in_flight() {
    let survivor = Survivor::start(true);
    let pid = survivor.run.pid();
    let state = tracking(pid);
    let stop_in_flight = state.training_termination.lock().await;
    survivor.run.exit_unreaped();
    let mut reader = std::pin::pin!(training_staging::wait_for_group_end(&state, pid));
    let two_graces = std::time::Duration::from_secs(1);
    assert!(tokio::time::timeout(two_graces, &mut reader).await.is_err());
    assert!(survivor.alive() && !survivor.signaled());
    drop(stop_in_flight);
    reader.await.unwrap();
    assert!(!survivor.alive());
}

/// D17: the guardrails pause and resume a run only while its wrapper is there.
#[test]
fn the_guardrails_do_not_signal_a_group_without_its_wrapper() {
    let survivor = Survivor::start(false);
    let pid = survivor.run.pid();
    let term = || crate::commands::guardrails::signal_pid(pid, libc::SIGTERM);
    survivor.run.exit_unreaped();
    assert!(term().is_err());
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!survivor.signaled());
}

/// After an app crash the marker is all that is left of a run whose wrapper died first.
#[tokio::test]
async fn an_orphaned_trainer_without_its_wrapper_is_found_and_ended_only_if_verified() {
    use services::mlx_lifecycle::{marker_dir, scan_orphaned_mlx_processes, write_pid_marker};
    for verifiable in [true, false] {
        let mut survivor = Survivor::start(verifiable);
        let pid = survivor.run.pid();
        let home = survivor.run.root.clone();
        let start = services::process::process_start_time(pid).unwrap();
        let marker = write_pid_marker(&home, "training", pid).await.unwrap();
        survivor.run.exit_unreaped();
        survivor.run.wait();
        let scan = scan_orphaned_mlx_processes(&marker_dir(&home), &[]).await;
        let orphans = scan.unwrap().orphans;
        assert_eq!(orphans.len(), 1);
        assert_eq!((orphans[0].pid, orphans[0].verified), (pid, verifiable));
        // A marker younger than the trainer's group is not that group's marker.
        assert!(terminate_pid(pid, true, Some(start + 1000)).await.is_err());
        assert!(survivor.alive() && !survivor.signaled());
        let result = terminate_pid(pid, true, Some(start)).await;
        assert_eq!(result.is_ok(), verifiable, "{result:?}");
        assert_eq!(survivor.alive(), !verifiable);
        assert!(verifiable || !survivor.signaled());
        survivor.end_trainer();
        until("empty group", || !survivor.alive()).await;
        let scan = scan_orphaned_mlx_processes(&marker_dir(&home), &[]).await;
        assert!(scan.unwrap().orphans.is_empty());
        assert!(!marker.exists());
    }
}

/// The marker's age limit: a leaderless group older than the marker is not its run.
#[tokio::test]
async fn the_orphan_scan_does_not_verify_a_group_older_than_its_marker() {
    use services::mlx_lifecycle::{marker_dir, scan_orphaned_mlx_processes, write_pid_marker};
    let mut survivor = Survivor::start(true);
    let (pid, home) = (survivor.run.pid(), survivor.run.root.clone());
    let start = services::process::process_start_time(pid).unwrap();
    let marker = write_pid_marker(&home, "training", pid).await.unwrap();
    let content = std::fs::read_to_string(&marker).unwrap();
    let younger = content.replace(&start.to_string(), &(start + 1000).to_string());
    std::fs::write(&marker, younger).unwrap();
    survivor.run.exit_unreaped();
    survivor.run.wait();
    let scan = scan_orphaned_mlx_processes(&marker_dir(&home), &[]).await;
    assert!(!scan.unwrap().orphans[0].verified);
}

/// The scan's verdict is binding: no termination is even attempted, so no event either.
#[tokio::test]
async fn an_unverified_orphan_is_refused_before_any_termination_attempt() {
    use services::mlx_lifecycle::{terminate_orphan_in, write_pid_marker};
    let app = super::reader_tests::app(MlxState::default());
    let mut survivor = Survivor::start(false);
    let (pid, home) = (survivor.run.pid(), survivor.run.root.clone());
    write_pid_marker(&home, "training", pid).await.unwrap();
    survivor.run.exit_unreaped();
    survivor.run.wait();
    let state = app.state::<MlxState>();
    let result = terminate_orphan_in(app.handle(), &state, home, pid).await;
    assert!(result.unwrap_err().contains("no longer an orphaned"));
    let guardrails = app.state::<crate::commands::guardrails::GuardrailState>();
    assert!(guardrails.last_event.lock().unwrap().is_none());
    assert!(survivor.alive() && !survivor.signaled());
}

/// An older reader must not touch the slot of the run that replaced its own.
#[tokio::test]
async fn ending_survivors_leaves_another_runs_slot_alone() {
    for verifiable in [true, false] {
        let survivor = Survivor::start(verifiable);
        let state = tracking(4242);
        survivor.run.exit_unreaped();
        let release = async {
            if !verifiable {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                survivor.end_trainer();
            }
        };
        let end = training_staging::wait_for_group_end(&state, survivor.run.pid());
        let _ = tokio::join!(end, release);
        assert_eq!(status(&state), "running");
        assert_eq!(stop_error(&state), None);
    }
}
