//! D68 wiring and process-level races. Only processes started here are signaled.
use std::os::unix::process::CommandExt;
use std::sync::atomic::AtomicU64;

use super::*;
use crate::test_wait::wait_for;

static NONCE: AtomicU64 = AtomicU64::new(0);

/// A process-group leader running a script whose argv the MLX classifier accepts.
pub(super) struct Run {
    /// `None` when the reader under test owns the child.
    child: Option<std::process::Child>,
    pid: u32,
    pub(super) root: std::path::PathBuf,
}

impl Run {
    pub(super) fn new_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kubemetal-d68-wiring-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("scripts/mlx")).unwrap();
        root
    }

    /// `body` runs after `ready` is defined; it must call `ready()` once set up. The alarm ends
    /// a script whose test process died before it could: several loop until told to go on.
    pub(super) fn command(root: &Path, body: &str) -> std::process::Command {
        let script = root.join("scripts/mlx/finetune_wrapper.py");
        std::fs::write(
            &script,
            format!(
                "import os,signal,sys,time\nsignal.alarm(600)\ndef ready(): open(sys.argv[1],'w').close()\n{body}\n"
            ),
        )
        .unwrap();
        let mut command = std::process::Command::new(resolve_cli_path("python3").unwrap());
        command.arg(&script).arg(root.join("ready"));
        command
    }

    pub(super) fn wait_ready(root: &Path) {
        wait_for("child ready", || root.join("ready").exists().then_some(()));
    }

    pub(super) fn start(body: &str) -> Self {
        let root = Self::new_root();
        let child = Self::command(&root, body).process_group(0).spawn().unwrap();
        // Built before the wait, so that a failed wait still ends the child.
        let run = Self {
            pid: child.id(),
            child: Some(child),
            root,
        };
        Self::wait_ready(&run.root);
        run
    }

    pub(super) fn owned_by_reader(pid: u32, root: std::path::PathBuf) -> Self {
        let run = Self {
            child: None,
            pid,
            root,
        };
        Self::wait_ready(&run.root);
        run
    }

    fn child(&mut self) -> &mut std::process::Child {
        self.child.as_mut().unwrap()
    }

    pub(super) fn sleeping() -> Self {
        Self::start("ready()\ntime.sleep(300)")
    }

    fn ignoring_sigterm() -> Self {
        Self::start("signal.signal(signal.SIGTERM,signal.SIG_IGN)\nready()\ntime.sleep(300)")
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(super) fn running(&mut self) -> bool {
        self.child().try_wait().unwrap().is_none()
    }

    pub(super) fn wait(&mut self) -> std::process::ExitStatus {
        self.child().wait().unwrap()
    }

    /// Kills without reaping: what the app sees while the reader has not waited yet.
    pub(super) fn exit_unreaped(&self) {
        unsafe { libc::kill(self.pid() as i32, libc::SIGKILL) };
        while matches!(child_state(self.pid()), ChildState::Running) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

impl Run {
    /// A trainer can outlive the leader. Only members of this run's group that also name this
    /// run's directory are signaled.
    fn kill_group_stand_ins(&self) {
        let ps = std::process::Command::new("/bin/ps")
            .args(["-axww", "-o", "pid=,pgid=,command="])
            .output();
        let Ok(ps) = ps else { return };
        let root = self.root.to_string_lossy();
        for line in String::from_utf8_lossy(&ps.stdout).lines() {
            let mut fields = line.split_whitespace();
            let pid = fields.next().and_then(|f| f.parse::<i32>().ok());
            let group = fields.next().and_then(|f| f.parse::<u32>().ok());
            if let (Some(pid), true) = (pid, group == Some(self.pid)) {
                if line.contains(root.as_ref()) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if !matches!(child_state(self.pid), ChildState::NotOurs) {
            unsafe { libc::kill(self.pid as i32, libc::SIGKILL) };
        }
        self.kill_group_stand_ins();
        if let Some(child) = &mut self.child {
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(super) fn tracking(pid: u32) -> MlxState {
    let state = MlxState::default();
    *state.training.lock().unwrap() = Some(TrainingStatus {
        pid,
        status: "running".into(),
        current_iter: 0,
        total_iters: 1,
        last_loss: None,
        adapter_path: None,
        error: None,
        adapter_name: "d68".into(),
        mlflow_run_id: None,
        stop_error: None,
    });
    *state.training_stop.lock().unwrap() = Some((pid, Arc::new(AtomicBool::new(false))));
    state
}

pub(super) fn status(state: &MlxState) -> String {
    state
        .training
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .status
        .clone()
}

pub(super) fn intent(state: &MlxState) -> bool {
    let stop = state.training_stop.lock().unwrap();
    stop.as_ref().unwrap().1.load(Ordering::SeqCst)
}

pub(super) fn config() -> FineTuneConfig {
    serde_json::from_value(serde_json::json!({
        "model_path": "m", "data_path": "d", "iters": 1, "batch_size": 1,
        "learning_rate": 0.1, "adapter_name": "next"
    }))
    .unwrap()
}

#[tokio::test]
async fn the_kill_command_path_goes_through_the_stop_state_machine() {
    let run = Run::sleeping();
    let pid = run.pid();
    let state = tracking(pid);
    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(true));
    assert_eq!(status(&state), "killed");
    assert!(
        intent(&state),
        "stop intent not recorded: stop() was bypassed"
    );
}

/// The trainer finished and the reader has not reaped it yet: nothing to stop, no error,
/// and the run is left to finish normally (D45).
#[tokio::test]
async fn a_run_that_already_exited_is_reported_finished_and_left_alone() {
    let run = Run::sleeping();
    let pid = run.pid();
    let state = tracking(pid);
    run.exit_unreaped();
    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(false));
    assert_eq!(status(&state), "running");
    assert!(!intent(&state));
}

/// A pid reused after the reader reaped the wrapper: not our child, never signaled.
#[tokio::test]
async fn a_process_that_is_not_our_child_is_not_signaled() {
    for own_group in [true, false] {
        // The helper exits at once, so the sleep is reparented away from this test.
        let spawn = format!(
            "import subprocess\np=subprocess.Popen(['/bin/sleep','300'],\
             stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,start_new_session={})\nprint(p.pid)",
            if own_group { "True" } else { "False" }
        );
        let output = std::process::Command::new(resolve_cli_path("python3").unwrap())
            .args(["-c", &spawn])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap();
        let start = services::process::process_start_time(pid).unwrap();
        let state = tracking(pid);
        let result = kill_tracked_mlx_process(&state, pid).await;
        std::thread::sleep(std::time::Duration::from_millis(100));
        let alive = services::process::process_start_time(pid) == Some(start);
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert!(alive, "signaled a foreign process: group={own_group}");
        assert_eq!(result, Ok(false), "group={own_group}");
    }
}

#[tokio::test]
async fn start_is_refused_while_stopping_and_after_a_failed_stop() {
    let state = tracking(4242);
    training_staging::stop(&state, 4242, || false, async {
        assert!(claim_training_slot(&state, &config()).is_err());
        Err(StopFailure {
            signal_sent: false,
            message: "injected".into(),
        })
    })
    .await
    .unwrap_err();
    assert!(claim_training_slot(&state, &config()).is_err());
    assert_eq!(state.training.lock().unwrap().as_ref().unwrap().pid, 4242);
}

/// Nothing reaps the leader here, as when the reader is starved or still hashing.
#[tokio::test]
async fn an_exited_but_unreaped_child_counts_as_gone() {
    // Already a zombie: SIGTERM to its group answers EPERM.
    let run = Run::sleeping();
    run.exit_unreaped();
    assert_eq!(terminate_pid(run.pid(), true, None).await, Ok(()), "zombie");
    // Exits during the grace period, single pid and group.
    for group in [false, true] {
        let run = Run::sleeping();
        assert_eq!(
            terminate_pid(run.pid(), group, None).await,
            Ok(()),
            "{group}"
        );
        // Ends only on SIGKILL.
        let run = Run::ignoring_sigterm();
        let start = services::process::process_start_time(run.pid());
        assert_eq!(
            terminate_pid(run.pid(), group, start).await,
            Ok(()),
            "{group}"
        );
    }
    // The flaky case: a paused group whose leader handles SIGTERM.
    let run = Run::start(
        "def stop(s,f):\n signal.signal(s,signal.SIG_DFL)\n os.kill(os.getpid(),s)\n\
         signal.signal(signal.SIGTERM,stop)\nready()\nfor _ in range(30000): time.sleep(.01)",
    );
    assert_eq!(unsafe { libc::kill(-(run.pid() as i32), libc::SIGSTOP) }, 0);
    assert_eq!(terminate_pid(run.pid(), true, None).await, Ok(()), "paused");
}

async fn terminate_with(run: &Run, seams: StopSeams) -> Result<(), StopFailure> {
    terminate_pid_with_seams(
        run.pid(),
        true,
        None,
        services::process::process_group_members,
        seams,
    )
    .await
}

#[tokio::test]
async fn a_target_still_there_after_sigkill_is_a_failed_stop() {
    let mut run = Run::ignoring_sigterm();
    let seams = StopSeams {
        sigkill: Some(Box::new(|_| 0)),
        ..Default::default()
    };
    let failure = terminate_with(&run, seams).await.unwrap_err();
    assert!(failure.message.contains("still exiting"), "{failure:?}");
    assert!(run.running());
}

#[tokio::test]
async fn a_pid_reused_after_the_grace_period_is_never_sigkilled() {
    let mut run = Run::ignoring_sigterm();
    let killed = Arc::new(AtomicBool::new(false));
    let record = killed.clone();
    let seams = StopSeams {
        start_time: Some(Arc::new(|pid| {
            services::process::process_start_time(pid).map(|start| start + 1)
        })),
        sigkill: Some(Box::new(move |_| {
            record.store(true, Ordering::SeqCst);
            0
        })),
        ..Default::default()
    };
    assert_eq!(terminate_with(&run, seams).await, Ok(()));
    assert!(
        !killed.load(Ordering::SeqCst),
        "SIGKILL sent to a reused pid"
    );
    assert!(run.running());
}

#[tokio::test]
async fn an_exit_just_before_sigterm_is_success() {
    let run = Run::sleeping();
    let pid = run.pid() as i32;
    let seams = StopSeams {
        before_sigterm: Some(Box::new(move || {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            wait_for("exit", || {
                (!matches!(child_state(pid as u32), ChildState::Running)).then_some(())
            });
        })),
        ..Default::default()
    };
    assert_eq!(terminate_with(&run, seams).await, Ok(()));
}
