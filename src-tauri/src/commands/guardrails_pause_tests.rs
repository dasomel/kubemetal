//! #370: what the guardrail loop does when an automatic pause fails. The clock is paused and
//! only processes these tests created are signaled.
use super::*;
use crate::test_wait::{eventually, wait_for, without_timers, ChildGuard, GroupKill};
use std::future::Future;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};

type App = tauri::App<MockRuntime>;

/// Host readings the test changes while the loop runs.
#[derive(Default)]
struct Host {
    level: Mutex<&'static str>,
    /// `None`: the power source could not be read.
    on_battery: Mutex<Option<bool>>,
    thermal: Mutex<Option<&'static str>>,
    memory_reads: AtomicUsize,
    battery_reads: AtomicUsize,
    thermal_reads: AtomicUsize,
    stops: AtomicUsize,
}

impl Host {
    fn set(&self, level: &'static str, on_battery: bool, thermal: &'static str) {
        *self.level.lock().unwrap() = level;
        *self.on_battery.lock().unwrap() = Some(on_battery);
        *self.thermal.lock().unwrap() = Some(thermal);
    }

    fn memory(&self) -> std::future::Ready<String> {
        self.memory_reads.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.level.lock().unwrap().to_string())
    }

    fn battery(&self) -> std::future::Ready<Option<bool>> {
        self.battery_reads.fetch_add(1, Ordering::SeqCst);
        std::future::ready(*self.on_battery.lock().unwrap())
    }

    fn thermal(&self) -> Option<String> {
        self.thermal_reads.fetch_add(1, Ordering::SeqCst);
        self.thermal.lock().unwrap().map(str::to_string)
    }
}

/// A live group leader of this test's own.
fn sleeper() -> ChildGuard {
    ChildGuard(
        std::process::Command::new("/bin/sleep")
            .arg("300")
            .process_group(0)
            .spawn()
            .unwrap(),
    )
}

fn app(pid: u32) -> App {
    let app = mock_builder()
        .manage(MlxState::default())
        .manage(GuardrailState::default())
        .build(mock_context(noop_assets()))
        .unwrap();
    *app.state::<MlxState>().training.lock().unwrap() =
        Some(crate::commands::mlx::TrainingStatus {
            pid,
            status: "running".into(),
            current_iter: 0,
            total_iters: 1,
            last_loss: None,
            adapter_path: None,
            error: None,
            adapter_name: String::new(),
            mlflow_run_id: None,
            stop_error: None,
        });
    let guardrails = app.state::<GuardrailState>();
    *guardrails.battery_pause_enabled.lock().unwrap() = true;
    *guardrails.thermal_pause_enabled.lock().unwrap() = true;
    app
}

fn edit_slot(
    handle: &tauri::AppHandle<MockRuntime>,
    edit: impl FnOnce(&mut crate::commands::mlx::TrainingStatus),
) {
    let state = handle.state::<MlxState>();
    let mut guard = state.training.lock().unwrap();
    edit(guard.as_mut().unwrap());
}

fn status(app: &App) -> String {
    let state = app.state::<MlxState>();
    let guard = state.training.lock().unwrap();
    guard.as_ref().unwrap().status.clone()
}

/// `(action, reason, details)` of every recorded event.
fn events(app: &App) -> Vec<(String, String, String)> {
    let state = app.state::<GuardrailState>();
    let events = state.recent_events.lock().unwrap();
    events
        .iter()
        .map(|e| {
            let details = e.details.clone().unwrap_or_default();
            (e.action.clone(), e.reason.clone(), details)
        })
        .collect()
}

fn reasons(app: &App) -> Vec<(String, String)> {
    events(app).into_iter().map(|e| (e.0, e.1)).collect()
}

fn failed(reason: &str) -> (String, String) {
    ("pause_failed".into(), reason.into())
}

/// The real loop on `host`'s readings.
fn run(
    app: &App,
    pid: u32,
    host: &Arc<Host>,
    stop: impl Fn(u32) -> Result<(), String> + Send + Sync + 'static,
) -> tokio::task::JoinHandle<()> {
    let (memory, battery, thermal) = (host.clone(), host.clone(), host.clone());
    let stops = host.clone();
    tokio::spawn(guardrail_loop_with(
        app.handle().clone(),
        pid,
        move || memory.memory(),
        move || battery.battery(),
        move || thermal.thermal(),
        move |pid| {
            stops.stops.fetch_add(1, Ordering::SeqCst);
            stop(pid)
        },
    ))
}

/// The real loop with a stop signal that fails while `working` is false.
fn start(app: &App, pid: u32, host: &Arc<Host>, working: bool) -> tokio::task::JoinHandle<()> {
    run(app, pid, host, move |pid| {
        if working {
            signal_pid(pid, libc::SIGSTOP)
        } else {
            Err("kill refused".into())
        }
    })
}

/// Lets the loop run `n` more ticks.
async fn ticks(n: u64) {
    tokio::time::sleep(Duration::from_secs(5 * n)).await;
}

/// The loop's first tick is consumed; sleeping half a period keeps later sleeps off a tick.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(2500)).await;
}

#[tokio::test(start_paused = true)]
async fn a_lasting_failure_is_recorded_once_and_retried() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("critical", false, "nominal");
    let task = start(&app, child.id(), &host, false);
    settle().await;
    ticks(12).await;
    task.abort();

    assert_eq!(status(&app), "running");
    assert_eq!(host.stops.load(Ordering::SeqCst), 12);
    assert_eq!(
        events(&app),
        vec![(
            "pause_failed".to_string(),
            "memory_pressure".to_string(),
            "level=critical, error=kill refused".to_string(),
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn a_cause_that_cleared_and_fails_again_is_recorded_again() {
    let causes = [
        ("memory_pressure", ("critical", false, "nominal")),
        ("battery", ("normal", true, "nominal")),
        ("thermal", ("normal", false, "serious")),
    ];
    for (cause, (level, battery, thermal)) in causes {
        let child = sleeper();
        let app = app(child.id());
        let host = Arc::new(Host::default());
        host.set(level, battery, thermal);
        let task = start(&app, child.id(), &host, false);
        settle().await;
        ticks(3).await;
        host.set("normal", false, "nominal");
        ticks(3).await;
        host.set(level, battery, thermal);
        ticks(3).await;
        task.abort();

        assert_eq!(reasons(&app), vec![failed(cause), failed(cause)]);
    }
}

/// An unreadable probe does not show that the condition is over (D22).
#[tokio::test(start_paused = true)]
async fn a_failed_reading_does_not_restart_the_failure() {
    for (level, thermal) in [("critical", "nominal"), ("normal", "serious")] {
        let child = sleeper();
        let app = app(child.id());
        let host = Arc::new(Host::default());
        host.set(level, false, thermal);
        let task = start(&app, child.id(), &host, false);
        settle().await;
        ticks(2).await;
        host.set("unknown", false, "nominal");
        *host.thermal.lock().unwrap() = None;
        ticks(2).await;
        host.set(level, false, thermal);
        ticks(2).await;
        task.abort();

        assert_eq!(events(&app).len(), 1, "{level} {thermal}");
    }
}

/// Memory is tried first. Battery, which holds throughout, is recorded once, when it is first
/// tried; memory, which ended and came back, is recorded again.
#[tokio::test(start_paused = true)]
async fn two_causes_are_recorded_once_each() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("critical", true, "nominal");
    let task = start(&app, child.id(), &host, false);
    settle().await;
    ticks(3).await;
    host.set("normal", true, "nominal");
    ticks(3).await;
    assert_eq!(
        reasons(&app),
        vec![failed("memory_pressure"), failed("battery")]
    );
    host.set("critical", true, "nominal");
    ticks(3).await;
    host.set("normal", true, "nominal");
    ticks(3).await;
    task.abort();

    assert_eq!(
        reasons(&app),
        vec![
            failed("memory_pressure"),
            failed("battery"),
            failed("memory_pressure"),
        ]
    );
}

/// A pause, here the user's, ends the continuous failure.
#[tokio::test(start_paused = true)]
async fn a_failure_after_a_pause_is_recorded_again() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("critical", false, "nominal");
    let task = start(&app, child.id(), &host, false);
    settle().await;
    ticks(2).await;
    edit_slot(app.handle(), |t| t.status = "paused".into());
    ticks(2).await;
    edit_slot(app.handle(), |t| t.status = "running".into());
    ticks(2).await;
    task.abort();

    assert_eq!(
        reasons(&app),
        vec![failed("memory_pressure"), failed("memory_pressure")]
    );
}

/// The status changes between the loop's read of it and the signal.
#[tokio::test(start_paused = true)]
async fn a_run_that_changed_under_the_tick_records_nothing() {
    type Race = fn(&mut crate::commands::mlx::TrainingStatus);
    let races: [(&str, Race); 6] = [
        ("stopping", |t| t.status = "stopping".into()),
        ("done", |t| t.status = "done".into()),
        ("error", |t| t.status = "error".into()),
        ("killed", |t| t.status = "killed".into()),
        ("replaced", |t| t.pid += 1),
        ("paused by the user", |t| t.status = "paused".into()),
    ];
    for (name, race) in races {
        let child = sleeper();
        let app = app(child.id());
        let host = Arc::new(Host::default());
        host.set("critical", false, "nominal");
        let (memory, stop, handle) = (host.clone(), host.clone(), app.handle().clone());
        let task = tokio::spawn(guardrail_loop_with(
            app.handle().clone(),
            child.id(),
            move || {
                edit_slot(&handle, race);
                memory.memory()
            },
            || std::future::ready(Some(false)),
            || None,
            move |_| {
                stop.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        ));
        settle().await;
        ticks(1).await;
        task.abort();

        assert_eq!(host.memory_reads.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(host.stops.load(Ordering::SeqCst), 0, "{name}");
        assert_eq!(events(&app), vec![], "{name}");
    }
}

/// The signal fails because the leader exited: the reader turns that into `stopping` (D68).
#[tokio::test(start_paused = true)]
async fn a_run_whose_leader_exited_records_nothing() {
    let child = ChildGuard(
        std::process::Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let pid = child.id();
    wait_for("leader exited", || {
        matches!(child_state(pid), ChildState::Exited(_)).then_some(())
    });
    let app = app(pid);
    let host = Arc::new(Host::default());
    host.set("critical", false, "nominal");
    let task = start(&app, pid, &host, true);
    settle().await;
    ticks(3).await;
    task.abort();

    assert_eq!(host.stops.load(Ordering::SeqCst), 3);
    assert_eq!(status(&app), "running");
    assert_eq!(events(&app), vec![]);
}

#[tokio::test(start_paused = true)]
async fn a_user_pause_during_a_tick_is_kept_and_resume_overrides_nothing() {
    let child = sleeper();
    let pid = child.id();
    let app = app(pid);
    let handle = app.handle().clone();
    let pauser = handle.clone();
    let task = tokio::spawn(guardrail_loop_with(
        handle.clone(),
        pid,
        move || {
            let handle = pauser.clone();
            async move {
                let stop = || signal_pid(pid, libc::SIGSTOP);
                // Only the first tick finds it running.
                let _ = pause_pid(&handle, pid, "paused", "manual", None, stop).await;
                "critical".to_string()
            }
        },
        || std::future::ready(Some(false)),
        || None,
        move |pid| signal_pid(pid, libc::SIGSTOP),
    ));
    settle().await;
    ticks(2).await;
    task.abort();

    assert_eq!(status(&app), "paused");
    resume_mlx_training(handle.clone()).await.unwrap();
    assert!(get_active_overrides(&handle, pid).is_empty());
    assert_eq!(
        reasons(&app),
        vec![
            ("pause".to_string(), "manual".to_string()),
            ("resume".to_string(), "manual".to_string()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_automatic_pause_still_works_and_is_recorded_once() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("critical", true, "serious");
    let task = start(&app, child.id(), &host, true);
    settle().await;
    ticks(6).await;
    task.abort();

    assert_eq!(status(&app), "paused_memory_pressure");
    assert_eq!(
        reasons(&app),
        vec![("pause".to_string(), "memory_pressure".to_string())]
    );
    let pid = child.id().to_string();
    wait_for("stopped", || {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .unwrap();
        out.stdout.starts_with(b"T").then_some(())
    });
}

/// The same when the run is resumed again before the loop's next tick could see it paused.
#[tokio::test(start_paused = true)]
async fn a_failure_after_a_successful_pause_is_recorded_again() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("critical", false, "nominal");
    let signals = AtomicUsize::new(0);
    // Only the second signal works.
    let task = run(&app, child.id(), &host, move |_| {
        match signals.fetch_add(1, Ordering::SeqCst) {
            1 => Ok(()),
            _ => Err("kill refused".into()),
        }
    });
    settle().await;
    ticks(2).await;
    assert_eq!(status(&app), "paused_memory_pressure");
    edit_slot(app.handle(), |t| t.status = "running".into());
    ticks(2).await;
    task.abort();

    assert_eq!(
        reasons(&app),
        vec![
            failed("memory_pressure"),
            ("pause".to_string(), "memory_pressure".to_string()),
            failed("memory_pressure"),
        ]
    );
}

/// A command that never ends by itself within a test.
fn hanging() -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("/bin/sleep");
    cmd.arg("300");
    cmd
}

/// The loop with a battery read that goes through the production bounded read and hangs.
fn start_with_hanging_battery(
    app: &App,
    pid: u32,
    host: &Arc<Host>,
) -> tokio::task::JoinHandle<()> {
    let memory = host.clone();
    tokio::spawn(guardrail_loop_with(
        app.handle().clone(),
        pid,
        move || memory.memory(),
        || async {
            static UNREAPED: AtomicUsize = AtomicUsize::new(0);
            let text = bounded_stdout(hanging(), &UNREAPED).await;
            text.map(|t| parse_on_battery(&t))
        },
        || None,
        move |pid| signal_pid(pid, libc::SIGSTOP),
    ))
}

#[tokio::test(start_paused = true)]
async fn critical_memory_pauses_without_waiting_for_the_battery() {
    let child = sleeper();
    let app = app(child.id());
    let memory = Arc::new(Host::default());
    memory.set("critical", false, "nominal");
    let read = memory.clone();
    let task = tokio::spawn(guardrail_loop_with(
        app.handle().clone(),
        child.id(),
        move || read.memory(),
        std::future::pending::<Option<bool>>,
        || None,
        move |pid| signal_pid(pid, libc::SIGSTOP),
    ));
    settle().await;
    ticks(1).await;
    task.abort();

    assert_eq!(status(&app), "paused_memory_pressure");
}

#[tokio::test(start_paused = true)]
async fn a_hung_battery_read_does_not_stall_the_loop() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("normal", false, "nominal");
    let task = start_with_hanging_battery(&app, child.id(), &host);
    settle().await;
    ticks(3).await;
    host.set("critical", false, "nominal");
    ticks(2).await;
    task.abort();

    assert_eq!(status(&app), "paused_memory_pressure");
}

#[tokio::test(start_paused = true)]
async fn a_memory_pause_reads_nothing_else_on_that_tick() {
    for working in [true, false] {
        let child = sleeper();
        let app = app(child.id());
        let host = Arc::new(Host::default());
        host.set("critical", true, "serious");
        let task = start(&app, child.id(), &host, working);
        settle().await;
        ticks(3).await;
        task.abort();

        assert!(host.memory_reads.load(Ordering::SeqCst) >= 1);
        assert_eq!(host.battery_reads.load(Ordering::SeqCst), 0, "{working}");
        assert_eq!(host.thermal_reads.load(Ordering::SeqCst), 0, "{working}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_power_source_neither_pauses_nor_ends_the_condition() {
    let child = sleeper();
    let app = app(child.id());
    let host = Arc::new(Host::default());
    host.set("normal", false, "nominal");
    *host.on_battery.lock().unwrap() = None;
    let task = start(&app, child.id(), &host, false);
    settle().await;
    ticks(2).await;
    assert_eq!(host.stops.load(Ordering::SeqCst), 0);

    host.set("normal", true, "nominal");
    ticks(2).await;
    *host.on_battery.lock().unwrap() = None;
    ticks(2).await;
    host.set("normal", true, "nominal");
    ticks(2).await;
    task.abort();

    assert_eq!(host.stops.load(Ordering::SeqCst), 4);
    assert_eq!(reasons(&app), vec![failed("battery")]);
}

/// A user pause and resume can fall between a refused pause and the second look, which then
/// finds the run `running` again: only the kind of refusal tells that nothing failed.
#[tokio::test]
async fn a_pause_that_did_not_apply_is_never_recorded() {
    let child = sleeper();
    let pid = child.id();
    let app = app(pid);
    edit_slot(app.handle(), |t| t.status = "paused".into());
    let state = app.state::<MlxState>();
    let refused = signal_transition(&state.training, pid, "paused_battery", || {
        panic!("signaled a paused run")
    });
    edit_slot(app.handle(), |t| t.status = "running".into());

    let mut reported = HashSet::new();
    let handle = app.handle();
    note_pause_attempt(handle, pid, "battery", "d", refused, &mut reported);
    assert_eq!(events(&app), vec![]);
    assert!(reported.is_empty());

    let failure = signal_transition(&state.training, pid, "paused_battery", || {
        Err("kill refused".into())
    });
    note_pause_attempt(handle, pid, "battery", "d", failure, &mut reported);
    assert_eq!(reasons(&app), vec![failed("battery")]);
}

#[tokio::test(start_paused = true)]
async fn a_read_that_times_out_is_unknown_and_its_process_is_ended() {
    let child = hanging()
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let _cleanup = GroupKill(pid);

    static UNREAPED: AtomicUsize = AtomicUsize::new(0);
    let read = stdout_within(child, PROBE_LIMIT, &UNREAPED);
    let out = tokio::time::timeout(crate::test_wait::HANG_LIMIT, read).await;
    assert_eq!(out.expect("the read is not bounded"), None);

    tokio::time::resume();
    eventually("child ended and reaped", || {
        matches!(child_state(pid), ChildState::NotOurs).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_read_returns_output_only_on_success() {
    let mut echo = tokio::process::Command::new("/bin/echo");
    echo.arg("4");
    static UNREAPED: AtomicUsize = AtomicUsize::new(0);
    let out = without_timers("echo", bounded_stdout(echo, &UNREAPED)).await;
    assert_eq!(out.as_deref(), Some("4\n"));
    let failing = tokio::process::Command::new("/usr/bin/false");
    let out = without_timers("false", bounded_stdout(failing, &UNREAPED)).await;
    assert_eq!(out, None);
}

#[tokio::test]
async fn a_dropped_probe_ends_its_process() {
    let file = std::env::temp_dir().join(format!("km-probe-{}", std::process::id()));
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "echo $$ > \"$0\"; exec /bin/sleep 300"])
        .arg(&file)
        .process_group(0);
    let written = file.clone();
    let pid = without_timers("probe started", async move {
        let started = tokio::task::spawn_blocking(move || {
            wait_for("pid", || {
                let text = std::fs::read_to_string(&written).ok()?;
                text.strip_suffix('\n')?.parse::<u32>().ok()
            })
        });
        static UNREAPED: AtomicUsize = AtomicUsize::new(0);
        tokio::select! {
            _ = bounded_stdout(cmd, &UNREAPED) => panic!("the probe ended by itself"),
            pid = started => pid.unwrap(),
        }
    })
    .await;
    let _cleanup = GroupKill(pid);
    let _ = std::fs::remove_file(&file);

    eventually("probe process ended", || {
        (!matches!(child_state(pid), ChildState::Running)).then_some(())
    })
    .await;
}

/// The signal failed, and the run changed before the second look.
#[test]
fn a_failure_is_not_recorded_once_the_run_has_changed() {
    type Change = fn(&mut crate::commands::mlx::TrainingStatus);
    let changes: [(&str, Change); 4] = [
        ("stopping", |t| t.status = "stopping".into()),
        ("ended", |t| t.status = "done".into()),
        ("paused", |t| t.status = "paused".into()),
        ("replaced", |t| t.pid += 1),
    ];
    for (name, change) in changes {
        let child = sleeper();
        let app = app(child.id());
        edit_slot(app.handle(), change);
        let failure = Err(TransitionError::Signal("kill refused".into()));
        let mut reported = HashSet::new();
        note_pause_attempt(
            app.handle(),
            child.id(),
            "battery",
            "d",
            failure,
            &mut reported,
        );
        assert_eq!(events(&app), vec![], "{name}");
        assert!(reported.is_empty(), "{name}");
    }
}

/// A memory reading that has to wait for anything, a process start above all, is slowest just
/// when memory is short. It must be there on the first poll.
#[tokio::test]
async fn the_memory_reading_is_ready_on_its_first_poll() {
    let reading = std::pin::pin!(measure_memory_pressure_level());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let first = reading.poll(&mut context);
    assert!(first.is_ready(), "the memory reading waited");
}

/// The value read in this process is the one the `sysctl` command prints on this Mac.
#[tokio::test]
async fn the_memory_reading_matches_the_sysctl_command() {
    let command = || {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .unwrap();
        assert!(out.status.success());
        map_pressure_level(&String::from_utf8_lossy(&out.stdout))
    };
    // The level can change between two reads: compare only around a stable one.
    for _ in 0..50 {
        let before = command();
        let read = measure_memory_pressure_level().await;
        if command() == before {
            assert_ne!(read, "unknown");
            assert_eq!(read, before);
            return;
        }
    }
    panic!("the pressure level never held still");
}

/// A killed probe that has not been reaped yet, one stuck in the kernel for instance, must not
/// be joined by another on every tick.
#[tokio::test]
async fn no_probe_starts_while_the_killed_one_is_not_reaped() {
    static UNREAPED: AtomicUsize = AtomicUsize::new(0);
    let file = std::env::temp_dir().join(format!("km-unreaped-{}", std::process::id()));
    let touch = || {
        let mut cmd = tokio::process::Command::new("/usr/bin/touch");
        cmd.arg(&file);
        cmd
    };
    // Only the paused clock can end this one.
    tokio::time::pause();
    assert_eq!(bounded_stdout(hanging(), &UNREAPED).await, None);
    tokio::time::resume();
    assert_eq!(UNREAPED.load(Ordering::SeqCst), 1);

    // The reaping task cannot run before this test next waits, and with the clock frozen a
    // probe that did start would run to its end.
    let refused = without_timers("refused", bounded_stdout(touch(), &UNREAPED)).await;
    assert_eq!(refused, None);
    assert!(!file.exists(), "a second probe was started");

    eventually("killed probe reaped", || {
        (UNREAPED.load(Ordering::SeqCst) == 0).then_some(())
    })
    .await;
    let out = without_timers("touch", bounded_stdout(touch(), &UNREAPED)).await;
    assert_eq!(out.as_deref(), Some(""));
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_sysctl_value_is_used_only_when_the_call_returned_an_int() {
    assert_eq!(int_from_sysctl(0, 4, 4), Some(4));
    assert_eq!(int_from_sysctl(-1, 4, 4), None);
    assert_eq!(int_from_sysctl(0, 1, 4), None);
    assert_eq!(int_from_sysctl(0, 8, 4), None);

    assert!(read_sysctl_int(c"hw.ncpu").is_some_and(|cpus| cpus > 0));
    // 8 bytes, and a name that does not exist.
    assert_eq!(read_sysctl_int(c"hw.memsize"), None);
    assert_eq!(read_sysctl_int(c"kern.kubemetal_no_such_name"), None);
}

#[test]
fn a_pressure_reading_maps_to_its_level_and_a_failed_one_to_unknown() {
    for (value, level) in [(1, "normal"), (2, "warn"), (4, "critical"), (3, "unknown")] {
        assert_eq!(pressure_level_from(Some(value)), level);
    }
    assert_eq!(pressure_level_from(None), "unknown");
}
