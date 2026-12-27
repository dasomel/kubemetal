use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::Manager;

use super::*;
use crate::commands::guardrails::GuardrailState;
use crate::services::adapter_staging::{self, Attempt, AttemptSpec, AttemptState};
use crate::services::process::{process_group_is_empty, process_start_time};
use crate::test_wait::wait_for;

pub(crate) mod fake;
mod limits;
mod watched_exit;
use fake::Fake;

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "km-d69-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn attempt(&self, run_id: Option<&str>) -> Attempt {
        let spec = AttemptSpec {
            adapter_name: "d69".into(),
            runtime: "mlx-vlm".into(),
            base_model: "/base".into(),
            iters: 1,
            mlflow_run_id: run_id.map(str::to_owned),
        };
        adapter_staging::create_attempt(&self.0, &spec).unwrap()
    }

    /// A `running` record whose process is this one of the test's own choosing.
    fn running(&self, run_id: &str, pid: u32) -> Attempt {
        let mut attempt = self.attempt(Some(run_id));
        let start = process_start_time(pid).or(Some(1));
        adapter_staging::mark_running(&mut attempt, pid, start).unwrap();
        attempt
    }

    fn ended(&self, run_id: &str, state: AttemptState) {
        let mut attempt = self.running(run_id, dead_pid());
        adapter_staging::transition(&mut attempt, state).unwrap();
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").process_group(0).spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

fn set_state(attempt: &Attempt, state: &str) {
    let path = attempt.dir().join("attempt.json");
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["state"] = state.into();
    fs::write(path, record.to_string()).unwrap();
}

async fn round(home: &Path, url: &str, reported: &mut BTreeSet<String>) -> Vec<RecoveryEvent> {
    converge(home, url, reported).await
}

fn closed_port() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[tokio::test]
async fn a_dead_running_run_is_killed_at_its_newest_metric() {
    let (home, fake) = (Home::new(), Fake::start());
    let pid = dead_pid();
    home.running("dead", pid);
    fake.run("dead", "RUNNING", 1_000, &[5_000, 7_000, 6_000]);

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert_eq!(
        fake.updates(),
        [json!({"run_id": "dead", "status": "KILLED", "end_time": 7_000})]
    );
    assert_eq!(events.len(), 1);
    assert_eq!(
        (events[0].action, events[0].reason, events[0].pid),
        ("reconcile", "mlflow_run_killed", Some(pid))
    );
    assert_eq!(
        events[0].details,
        "run_id=dead, status=KILLED, end_time=7000, end_time_source=last_metric"
    );
}

#[tokio::test]
async fn a_run_without_metrics_ends_at_its_own_start() {
    let (home, fake) = (Home::new(), Fake::start());
    home.ended("quiet", AttemptState::Killed);
    fake.run("quiet", "RUNNING", 1_234, &[]);

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert_eq!(fake.updates()[0]["end_time"], 1_234);
    assert!(events[0].details.ends_with("end_time_source=run_start"));
}

#[tokio::test]
async fn the_recorded_outcome_picks_the_final_status() {
    for (state, status, reason) in [
        (AttemptState::Failed, "FAILED", "mlflow_run_failed"),
        (AttemptState::Killed, "KILLED", "mlflow_run_killed"),
    ] {
        let (home, fake) = (Home::new(), Fake::start());
        home.ended("over", state);
        fake.run("over", "RUNNING", 1_000, &[2_000]);

        let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

        assert_eq!(fake.updates()[0]["status"], status);
        assert_eq!(events[0].reason, reason);
    }
}

#[tokio::test]
async fn nothing_is_updated_without_a_running_reply_about_this_run() {
    let run = |id: &str, status: &str| {
        json!({"run": {"info": {"run_id": id, "status": status, "start_time": 1}, "data": {}}})
            .to_string()
    };
    for (reply, why) in [
        ((200, run("mine", "FINISHED")), "finished"),
        ((200, run("other", "RUNNING")), "another run"),
        ((200, "<html>".to_string()), "not JSON"),
        ((200, "{}".to_string()), "no run"),
        (
            (
                200,
                json!({"run": {"info": {"run_id": "mine", "start_time": 1}}}).to_string(),
            ),
            "no status",
        ),
        ((500, run("mine", "RUNNING")), "server error"),
        (
            (
                404,
                json!({"error_code": "RESOURCE_DOES_NOT_EXIST"}).to_string(),
            ),
            "unknown to the server",
        ),
    ] {
        let (home, fake) = (Home::new(), Fake::start());
        home.ended("mine", AttemptState::Killed);
        fake.script.lock().unwrap().get = Some(reply);

        let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

        assert_eq!(fake.script.lock().unwrap().gets, ["mine"], "{why}");
        assert!(fake.updates().is_empty(), "{why}");
        assert_eq!(events, [], "{why}");
    }
}

#[tokio::test]
async fn an_update_mlflow_does_not_confirm_is_one_failure_per_session() {
    let info = |id: &str, status: &str| json!({"run_info": {"run_id": id, "status": status}});
    for (reply, why) in [
        ((500, "boom".to_string()), "server error"),
        (
            (500, info("f", "KILLED").to_string()),
            "server error around a confirmation",
        ),
        ((200, "{}".to_string()), "empty reply"),
        ((200, "<html>".to_string()), "not JSON"),
        ((200, info("other", "KILLED").to_string()), "another run"),
        ((200, info("f", "RUNNING").to_string()), "still running"),
    ] {
        let (home, fake) = (Home::new(), Fake::start());
        home.ended("f", AttemptState::Killed);
        fake.run("f", "RUNNING", 1_000, &[]);
        fake.script.lock().unwrap().update = Some(reply);
        let mut reported = BTreeSet::new();

        let first = round(&home.0, &fake.url, &mut reported).await;
        let second = round(&home.0, &fake.url, &mut reported).await;

        assert_eq!(fake.updates().len(), 2, "{why}: it is tried again");
        assert_eq!(first.len(), 1, "{why}");
        assert_eq!(first[0].reason, "mlflow_reconcile_failed", "{why}");
        assert!(first[0].details.contains(", error="), "{why}");
        assert_eq!(second, [], "{why}");
    }
}

#[tokio::test]
async fn runs_not_proven_over_are_never_asked_about() {
    let (home, fake) = (Home::new(), Fake::start());
    // Alive: this very test process.
    home.running("live", std::process::id());
    // The leader is gone but its group is not (D68).
    let mut leader = Command::new("sh")
        .args(["-c", "sleep 600 >/dev/null 2>&1 &"])
        .process_group(0)
        .spawn()
        .unwrap();
    leader.wait().unwrap();
    home.running("survivor", leader.id());
    for state in [
        "created",
        "exited_ok",
        "verified",
        "verified_unpromoted",
        "promoted",
        "something_new",
    ] {
        set_state(&home.running(state, dead_pid()), state);
    }
    let mut no_id = home.attempt(None);
    adapter_staging::transition(&mut no_id, AttemptState::Failed).unwrap();

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert!(!process_group_is_empty(leader.id()), "the survivor lived");
    unsafe { libc::killpg(leader.id() as i32, libc::SIGKILL) };
    wait_for("the survivor to end", || {
        process_group_is_empty(leader.id()).then_some(())
    });
    assert_eq!(fake.requests(), 0);
    assert_eq!(events, []);
}

#[tokio::test]
async fn an_unreachable_mlflow_is_tried_again_at_the_next_round() {
    let (home, fake) = (Home::new(), Fake::start());
    home.ended("later", AttemptState::Killed);
    fake.run("later", "RUNNING", 1_000, &[]);
    let mut reported = BTreeSet::new();

    assert_eq!(round(&home.0, &closed_port(), &mut reported).await, []);
    let events = round(&home.0, &fake.url, &mut reported).await;

    assert_eq!(events[0].reason, "mlflow_run_killed");
}

#[tokio::test]
async fn a_round_stops_at_the_first_unanswered_request() {
    let (home, fake) = (Home::new(), Fake::start());
    home.ended("a", AttemptState::Killed);
    home.ended("b", AttemptState::Killed);
    fake.script.lock().unwrap().hang_up = true;

    assert_eq!(round(&home.0, &fake.url, &mut BTreeSet::new()).await, []);
    assert_eq!(fake.requests(), 1);
}

#[tokio::test]
async fn a_second_round_finds_the_run_closed_and_changes_nothing() {
    let (home, fake) = (Home::new(), Fake::start());
    home.ended("once", AttemptState::Killed);
    fake.run("once", "RUNNING", 1_000, &[]);
    let record = || {
        let staging = home.0.join("adapter-staging");
        let dir = fs::read_dir(staging).unwrap().next().unwrap().unwrap();
        fs::read(dir.path().join("attempt.json")).unwrap()
    };
    let before = record();
    let app = app();

    round_at(app.handle(), &home.0, &fake.url).await;
    round_at(app.handle(), &home.0, &fake.url).await;

    assert_eq!(fake.updates().len(), 1);
    assert_eq!(history(&app), ["mlflow_run_killed"]);
    assert_eq!(record(), before, "D46: nothing is written to remember it");
}

fn app() -> tauri::App<MockRuntime> {
    mock_builder()
        .manage(GuardrailState::default())
        .build(mock_context(noop_assets()))
        .unwrap()
}

fn history(app: &tauri::App<MockRuntime>) -> Vec<String> {
    let state = app.state::<GuardrailState>();
    let events = state.recent_events.lock().unwrap();
    events.iter().map(|event| event.reason.clone()).collect()
}
