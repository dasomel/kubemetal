//! #370: what the guardrail loop does when an automatic pause fails. The clock is paused and
//! only processes these tests created are signaled.
use super::*;
use crate::test_wait::{wait_for, ChildGuard};
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};

type App = tauri::App<MockRuntime>;

/// Host readings the test changes while the loop runs.
#[derive(Default)]
struct Host {
    level: Mutex<&'static str>,
    on_battery: Mutex<bool>,
    thermal: Mutex<Option<&'static str>>,
    reads: AtomicUsize,
    stops: AtomicUsize,
}

impl Host {
    fn set(&self, level: &'static str, on_battery: bool, thermal: &'static str) {
        *self.level.lock().unwrap() = level;
        *self.on_battery.lock().unwrap() = on_battery;
        *self.thermal.lock().unwrap() = Some(thermal);
    }

    fn readings(&self) -> HostReadings {
        self.reads.fetch_add(1, Ordering::SeqCst);
        HostReadings {
            memory_pressure: self.level.lock().unwrap().to_string(),
            on_battery: *self.on_battery.lock().unwrap(),
            thermal_state: self.thermal.lock().unwrap().map(str::to_string),
        }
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

/// The real loop with a stop signal that fails while `working` is false.
fn start(app: &App, pid: u32, host: &Arc<Host>, working: bool) -> tokio::task::JoinHandle<()> {
    let (read, stop) = (host.clone(), host.clone());
    tokio::spawn(guardrail_loop_with(
        app.handle().clone(),
        pid,
        move || std::future::ready(read.readings()),
        move |pid| {
            stop.stops.fetch_add(1, Ordering::SeqCst);
            if working {
                signal_pid(pid, libc::SIGSTOP)
            } else {
                Err("kill refused".into())
            }
        },
    ))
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
        let (read, stop, handle) = (host.clone(), host.clone(), app.handle().clone());
        let task = tokio::spawn(guardrail_loop_with(
            app.handle().clone(),
            child.id(),
            move || {
                edit_slot(&handle, race);
                std::future::ready(read.readings())
            },
            move |_| {
                stop.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        ));
        settle().await;
        ticks(1).await;
        task.abort();

        assert_eq!(host.reads.load(Ordering::SeqCst), 1, "{name}");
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
                HostReadings {
                    memory_pressure: "critical".into(),
                    on_battery: false,
                    thermal_state: None,
                }
            }
        },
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
    let (read, stop) = (host.clone(), host.clone());
    // Only the second signal works.
    let task = tokio::spawn(guardrail_loop_with(
        app.handle().clone(),
        child.id(),
        move || std::future::ready(read.readings()),
        move |_| match stop.stops.fetch_add(1, Ordering::SeqCst) {
            1 => Ok(()),
            _ => Err("kill refused".into()),
        },
    ));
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
