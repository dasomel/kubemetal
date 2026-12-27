//! The MLflow run id as the real reader handles it (D69).
use super::reader_tests::{app, Reader, WAIT_FOR_GO};
use super::stop_tests::{tracking, Run};
use super::*;
use crate::services::mlx_lifecycle::mlflow_convergence::{self, tests::fake::Fake};

/// Feeds `script`'s stdout to the real reader for a running attempt of a temporary home.
async fn read_events(script: &str, read_only_record: bool) -> (Attempt, TrainingStatus, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let root = Run::new_root();
    let spec = AttemptSpec {
        adapter_name: "d69".into(),
        runtime: "mlx-lm".into(),
        base_model: "/base".into(),
        iters: 9,
        mlflow_run_id: None,
    };
    let mut attempt = adapter_staging::create_attempt(&root, &spec).unwrap();
    adapter_staging::mark_running(&mut attempt, std::process::id(), Some(1)).unwrap();
    let dir = attempt.dir();
    let mode = if read_only_record { 0o500 } else { 0o700 };
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", script])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let app = app(tracking(1));
    let lines = OutputLines::new(child.stdout.take().unwrap(), None);
    read_stdout_lines(app.handle().clone(), 1, lines, &mut attempt).await;
    child.wait().await.unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let slot = app.state::<MlxState>().training.lock().unwrap().clone();
    (attempt, slot.unwrap(), root)
}

const RUN_STARTED: &str = r#"echo '{"type":"mlflow_run_started","run_id":"run-377"}'
echo '{"type":"progress","iter":3}'"#;

fn saved_run_id(attempt: &Attempt) -> serde_json::Value {
    let bytes = std::fs::read(attempt.dir().join("attempt.json")).unwrap();
    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["mlflow_run_id"].clone()
}

#[tokio::test]
async fn the_mlflow_run_id_is_saved_with_the_attempt() {
    let (attempt, status, root) = read_events(RUN_STARTED, false).await;
    assert_eq!(saved_run_id(&attempt), "run-377");
    assert_eq!(attempt.record().mlflow_run_id.as_deref(), Some("run-377"));
    assert_eq!(status.current_iter, 3);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_failed_run_id_save_does_not_stop_the_training() {
    let (attempt, status, root) = read_events(RUN_STARTED, true).await;
    assert_eq!(saved_run_id(&attempt), serde_json::Value::Null);
    assert_eq!(
        attempt.record().mlflow_run_id,
        None,
        "nothing unsaved is claimed"
    );
    assert_eq!(status.current_iter, 3, "later events are still read");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_invalid_run_id_is_neither_saved_nor_kept() {
    for id in [r"a\u0000b".to_string(), "x".repeat(4_000)] {
        let script = format!(r#"printf '%s\n' '{{"type":"mlflow_run_started","run_id":"{id}"}}'"#);
        let (attempt, status, root) = read_events(&script, false).await;
        assert_eq!(saved_run_id(&attempt), serde_json::Value::Null);
        assert_eq!(status.mlflow_run_id, None);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn a_watched_exit_sends_the_time_the_reader_saw_it() {
    let fake = Fake::start();
    fake.run("watched-exit", "RUNNING", 1_000, &[2_000]);
    // The only test that moves this port; nothing here may reach a real MLflow.
    let port = fake.url.rsplit(':').next().unwrap().parse().unwrap();
    ports::set_assigned("mlflow", port);

    let before = mlflow_convergence::now_ms();
    let body = format!(
        "{WAIT_FOR_GO}wait()\nprint(json.dumps(dict(type='mlflow_run_started',run_id='watched-exit')),\
         flush=True)\nos.kill(os.getpid(),9)"
    );
    let mut reader = Reader::start(&body).await;
    reader.go();
    reader.finish().await;
    let after = mlflow_convergence::now_ms();
    ports::set_assigned("mlflow", 0);

    let updates = fake.updates();
    assert_eq!(updates.len(), 1);
    let end = updates[0]["end_time"].as_i64().unwrap();
    assert!(
        (before..=after).contains(&end),
        "{before} <= {end} <= {after}"
    );
}
