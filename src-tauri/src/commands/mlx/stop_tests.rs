//! D68 wiring and process-level races. Only processes started here are signaled.
use std::os::unix::process::CommandExt;
use std::sync::atomic::AtomicU64;

use super::*;

static NONCE: AtomicU64 = AtomicU64::new(0);

/// A process-group leader running a script whose argv the MLX classifier accepts.
struct Run {
    child: std::process::Child,
    root: std::path::PathBuf,
}

impl Run {
    /// `body` runs after `ready` is defined; it must call `ready()` once set up.
    fn start(body: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "kubemetal-d68-wiring-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let script = root.join("scripts/mlx/finetune_wrapper.py");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        let ready = root.join("ready");
        std::fs::write(
            &script,
            format!(
                "import os,signal,sys,time\ndef ready(): open(sys.argv[1],'w').close()\n{body}\n"
            ),
        )
        .unwrap();
        let child = std::process::Command::new(resolve_cli_path("python3").unwrap())
            .arg(&script)
            .arg(&ready)
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "child never ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Self { child, root }
    }

    fn sleeping() -> Self {
        Self::start("ready()\ntime.sleep(30)")
    }

    fn ignoring_sigterm() -> Self {
        Self::start("signal.signal(signal.SIGTERM,signal.SIG_IGN)\nready()\ntime.sleep(30)")
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Kills without reaping: what the app sees while the reader has not waited yet.
    fn exit_unreaped(&self) {
        unsafe { libc::kill(self.pid() as i32, libc::SIGKILL) };
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn tracking(pid: u32, recorded_start: Option<u64>) -> MlxState {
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
    *state.training_start_time.lock().unwrap() = recorded_start.map(|start| (pid, start));
    state
}

fn status(state: &MlxState) -> String {
    state
        .training
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .status
        .clone()
}

fn intent(state: &MlxState) -> bool {
    let stop = state.training_stop.lock().unwrap();
    stop.as_ref().unwrap().1.load(Ordering::SeqCst)
}

fn config() -> FineTuneConfig {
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
    let state = tracking(pid, services::process::process_start_time(pid));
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
    let state = tracking(pid, services::process::process_start_time(pid));
    run.exit_unreaped();
    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(false));
    assert_eq!(status(&state), "running");
    assert!(!intent(&state));
}

#[tokio::test]
async fn a_child_with_another_start_time_is_not_signaled() {
    let mut run = Run::sleeping();
    let pid = run.pid();
    let start = services::process::process_start_time(pid).unwrap();
    let state = tracking(pid, Some(start - 1000));
    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(false));
    assert!(run.running(), "a process the run does not own was signaled");
}

/// A pid reused after the reader reaped the trainer: not our child, never signaled,
/// with or without a recorded start time.
#[tokio::test]
async fn a_process_that_is_not_our_child_is_not_signaled() {
    for (own_group, recorded) in [(true, false), (false, false), (true, true), (false, true)] {
        // The helper exits at once, so the sleep is reparented away from this test.
        let spawn = format!(
            "import subprocess\np=subprocess.Popen(['/bin/sleep','30'],\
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
        let state = tracking(pid, recorded.then_some(start - 1000));
        let result = kill_tracked_mlx_process(&state, pid).await;
        std::thread::sleep(std::time::Duration::from_millis(100));
        let alive = services::process::process_start_time(pid) == Some(start);
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert!(
            alive,
            "signaled a foreign process: group={own_group} recorded={recorded}"
        );
        assert_eq!(result, Ok(false), "group={own_group} recorded={recorded}");
    }
}

#[tokio::test]
async fn start_is_refused_while_stopping_and_after_a_failed_stop() {
    let state = tracking(4242, None);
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
         signal.signal(signal.SIGTERM,stop)\nready()\nfor _ in range(3000): time.sleep(.01)",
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
            std::thread::sleep(std::time::Duration::from_millis(200));
        })),
        ..Default::default()
    };
    assert_eq!(terminate_with(&run, seams).await, Ok(()));
}
