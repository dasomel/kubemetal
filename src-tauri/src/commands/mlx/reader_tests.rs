//! The real `run_training_reader` on Tauri's mock runtime, with processes started here.
use std::time::Duration;

use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::Listener;

use super::stop_tests::{status, tracking, Run};
use super::survivor_tests::{terminal_only_without_trainer, until, Survivor};
use super::*;
use crate::commands::guardrails::GuardrailState;
use crate::services::mlx_lifecycle::write_pid_marker;

pub(super) fn app(state: MlxState) -> tauri::App<MockRuntime> {
    mock_builder()
        .manage(state)
        .manage(GuardrailState::default())
        .build(mock_context(noop_assets()))
        .unwrap()
}

struct Reader {
    app: tauri::App<MockRuntime>,
    run: Run,
    marker: PathBuf,
    final_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Reader {
    /// `body` gets the staging output directory as its second argument.
    async fn start(body: &str) -> Self {
        let root = Run::new_root();
        let home = root.join(".kubemetal");
        std::fs::create_dir_all(&home).unwrap();
        let spec = AttemptSpec {
            adapter_name: "d68".into(),
            runtime: "mlx-vlm".into(),
            base_model: "/base".into(),
            iters: 1,
            mlflow_run_id: None,
        };
        let mut attempt = adapter_staging::create_attempt(&home, &spec).unwrap();
        let mut command = tokio::process::Command::from(Run::command(&root, body));
        command.arg(attempt.out_dir());
        let child = training_staging::spawn(&mut command, &attempt).unwrap();
        let pid = child.id().unwrap();
        let run = Run::owned_by_reader(pid, root.clone());
        let start = services::process::process_start_time(pid);
        adapter_staging::mark_running(&mut attempt, pid, start).unwrap();
        let marker = write_pid_marker(&root, "training", pid).await.unwrap();
        let app = app(tracking(pid));
        let stopped = app
            .state::<MlxState>()
            .training_stop
            .lock()
            .unwrap()
            .clone();
        let final_path = attempt.final_path();
        let task = tokio::spawn(run_training_reader(
            app.handle().clone(),
            Some(root),
            child,
            attempt,
            stopped.unwrap().1,
            None,
            pid,
        ));
        Self {
            app,
            run,
            marker,
            final_path,
            task,
        }
    }

    fn state(&self) -> State<'_, MlxState> {
        self.app.state()
    }

    fn go(&self) {
        std::fs::write(self.run.root.join("go"), "").unwrap();
    }

    /// Fails instead of hanging when the reader never returns.
    async fn finish(&mut self) -> String {
        let ended = tokio::time::timeout(Duration::from_secs(20), &mut self.task).await;
        ended.expect("the reader never returned").unwrap();
        assert!(!self.marker.exists());
        status(&self.state())
    }
}

const WAIT_FOR_GO: &str = "import json,subprocess\nroot=os.path.dirname(sys.argv[1])\n\
    def wait():\n ready()\n while not os.path.exists(root+'/go'): time.sleep(.01)\n";
/// More output than one read, then the report, as the last thing before the exit.
const SUCCEED: &str = "out=sys.argv[2]\n\
    open(out+'/adapters.safetensors','w').write('w')\nopen(out+'/adapter_config.json','w').write('{}')\n\
    for i in range(500): print(json.dumps(dict(type='progress',iter=i,train_loss=1.0)))\n\
    print(json.dumps(dict(type='done',adapter_path=out)),flush=True)\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_run_is_promoted_and_reaped_only_after_that() {
    let mut reader = Reader::start(&format!("{WAIT_FOR_GO}wait()\n{SUCCEED}")).await;
    let pid = reader.run.pid();
    {
        // Promotion needs this lock, so nothing can be published while it is held here.
        let state = reader.state();
        let (locked, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _admission = state.adapter_admission.lock().unwrap();
                locked.send(()).unwrap();
                let _ = released.recv();
            });
            held.recv().unwrap();
            reader.go();
            // The runtime needs this thread: drive it until finalize is what is left.
            tokio::task::block_in_place(|| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while reader.marker.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(300));
            });
            let observed = (reader.marker.exists(), child_state(pid));
            drop(release);
            assert!(
                matches!(observed, (false, ChildState::Exited(_))),
                "(marker left, wrapper) before the outcome: {observed:?}"
            );
        });
    }
    assert_eq!(reader.finish().await, "done");
    assert!(reader.final_path.exists());
    let last = reader.state().training.lock().unwrap().clone().unwrap();
    assert_eq!(last.current_iter, 499);
}

#[tokio::test]
async fn a_failed_run_reports_its_stderr_and_is_reaped_before_the_event() {
    let body = format!("{WAIT_FOR_GO}wait()\nsys.stderr.write('boom')\nsys.exit(3)");
    let mut reader = Reader::start(&body).await;
    let pid = reader.run.pid();
    let seen = Arc::new(Mutex::new(None));
    let record = seen.clone();
    reader.app.listen_any("guardrail-event", move |_| {
        *record.lock().unwrap() = Some(matches!(child_state(pid), ChildState::NotOurs));
    });
    reader.go();
    assert_eq!(reader.finish().await, "error");
    let training = reader.state().training.lock().unwrap().clone().unwrap();
    assert_eq!(training.error.as_deref(), Some("boom"));
    assert_eq!(*seen.lock().unwrap(), Some(true), "wrapper left unreaped");
}

/// Stop, and a wrapper crash, with a trainer that outlives the wrapper; it may also hold the
/// output pipes.
#[tokio::test]
async fn the_reader_publishes_nothing_while_a_trainer_lives() {
    for (stop, holds_pipes) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut reader = Reader::start(&Survivor::body(true, holds_pipes)).await;
        let pid = reader.run.pid();
        let root = reader.run.root.clone();
        let survivor = Survivor::of(Run::owned_by_reader(pid, root));
        let marker = reader.marker.clone();
        {
            let state = reader.state();
            let act = async {
                if stop {
                    assert_eq!(kill_tracked_mlx_process(&state, pid).await, Ok(true));
                } else {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            };
            let marked = until("marker removed", || {
                let gone = !marker.exists();
                assert!(!gone || !survivor.alive(), "marker gone, trainer alive");
                gone
            });
            tokio::join!(
                act,
                marked,
                terminal_only_without_trainer(&state, &survivor)
            );
        }
        let expected = if stop { "killed" } else { "error" };
        assert_eq!(reader.finish().await, expected, "holds_pipes={holds_pipes}");
    }
}

/// A process outside the group that kept the pipes, silent or never silent, does not keep the
/// run open, and the report written just before the exit is still read.
#[tokio::test]
async fn a_process_that_left_the_group_cannot_hold_the_run_open() {
    for loop_body in ["time.sleep(.1)", "print('noise',flush=True)"] {
        let spawn = format!(
            "holder=subprocess.Popen([sys.executable,'-c','import time\\nend=time.time()+60\\nwhile time.time()<end: {}'],start_new_session=True)\n\
             open(root+'/holder','w').write(str(holder.pid))\n",
            loop_body.replace('\'', "\\'")
        );
        let mut reader = Reader::start(&format!("{WAIT_FOR_GO}{spawn}wait()\n{SUCCEED}")).await;
        let holder = std::fs::read_to_string(reader.run.root.join("holder")).unwrap();
        let holder: u32 = holder.parse().unwrap();
        let start = services::process::process_start_time(holder);
        reader.go();
        let outcome = tokio::time::timeout(Duration::from_secs(15), &mut reader.task).await;
        // SIGPIPE may already have ended the noisy one once the reader closed the pipe.
        let alive = start.is_some() && services::process::process_start_time(holder) == start;
        if alive {
            unsafe { libc::kill(holder as i32, libc::SIGKILL) };
        }
        assert!(outcome.is_ok(), "the run stayed open: {loop_body}");
        assert_eq!(status(&reader.state()), "done", "{loop_body}");
        assert!(alive || loop_body.contains("noise"));
    }
}

fn group_ended_long_ago() -> Option<GroupEnd> {
    let long_ago = tokio::time::Instant::now() - DRAIN_WAIT * 2;
    Some(tokio::sync::watch::channel(Some(long_ago)).1)
}

/// The final report may still be in the pipe when the group is found empty.
#[tokio::test]
async fn output_buffered_at_the_group_end_is_read_although_the_pipe_stays_open() {
    use tokio::io::AsyncWriteExt;
    let (mut still_open, output) = tokio::io::duplex(1024);
    still_open.write_all(b"progress\ndone\n").await.unwrap();
    let mut lines = OutputLines::new(output, group_ended_long_ago());
    assert_eq!(
        lines.next_line().await.unwrap().as_deref(),
        Some("progress")
    );
    assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("done"));
    assert_eq!(lines.next_line().await.unwrap(), None);
}

#[tokio::test]
async fn output_that_never_pauses_after_the_group_end_is_cut_off() {
    let mut lines = OutputLines::new(tokio::io::repeat(b'\n'), group_ended_long_ago());
    for _ in 0..DRAIN_BYTES {
        assert!(lines.next_line().await.unwrap().is_some());
    }
    assert_eq!(lines.next_line().await.unwrap(), None);
}
