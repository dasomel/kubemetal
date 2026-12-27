//! The exit this session watched, closed through the same function as a later round.
use super::*;

async fn in_session(app: &tauri::App<MockRuntime>, url: &str, run_id: &str) {
    let reconciliation = MlflowRunReconciliation {
        run_id: run_id.into(),
        status: "KILLED",
    };
    close_in_session(app.handle(), url, 42, &reconciliation, None, 9_000).await;
}

#[tokio::test]
async fn a_watched_exit_ends_the_run_at_the_observed_time() {
    let (fake, app) = (Fake::start(), app());
    fake.run("watched", "RUNNING", 1_000, &[2_000]);

    in_session(&app, &fake.url, "watched").await;

    assert_eq!(
        fake.updates(),
        [json!({"run_id": "watched", "status": "KILLED", "end_time": 9_000})]
    );
    assert_eq!(history(&app), ["mlflow_run_killed"]);
}

#[tokio::test]
async fn a_watched_exit_does_not_overwrite_a_finished_run() {
    let (fake, app) = (Fake::start(), app());
    fake.run("done", "FINISHED", 1_000, &[]);

    in_session(&app, &fake.url, "done").await;

    assert!(fake.updates().is_empty());
    assert!(history(&app).is_empty());
}

#[tokio::test]
async fn a_watched_exit_that_cannot_reach_mlflow_is_recorded_as_failed() {
    let app = app();

    in_session(&app, &closed_port(), "offline").await;

    assert_eq!(history(&app), ["mlflow_reconcile_failed"]);
}

#[tokio::test]
async fn a_run_the_server_lost_records_nothing_on_either_path() {
    let gone = (
        404,
        json!({"error_code": "RESOURCE_DOES_NOT_EXIST"}).to_string(),
    );
    for at_update in [false, true] {
        let (fake, app) = (Fake::start(), app());
        fake.run("lost", "RUNNING", 1_000, &[]);
        {
            let mut script = fake.script.lock().unwrap();
            if at_update {
                script.update = Some(gone.clone());
            } else {
                script.get = Some(gone.clone());
            }
        }

        in_session(&app, &fake.url, "lost").await;

        assert!(history(&app).is_empty(), "at_update={at_update}");
    }
}

#[tokio::test]
async fn a_failure_already_recorded_is_not_repeated_by_a_later_round() {
    let (home, fake, app) = (Home::new(), Fake::start(), app());
    home.ended("twice", AttemptState::Killed);
    fake.run("twice", "RUNNING", 1_000, &[]);
    fake.script.lock().unwrap().update = Some((500, "boom".into()));

    in_session(&app, &fake.url, "twice").await;
    round_at(app.handle(), &home.0, &fake.url).await;

    assert_eq!(fake.updates().len(), 2);
    assert_eq!(history(&app), ["mlflow_reconcile_failed"]);
}
