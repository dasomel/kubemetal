//! Replies and records a round must not trust, and when it gives up.
use super::*;

/// Two ended runs MLflow still reports as `RUNNING`.
fn two_running() -> (Home, Fake) {
    let (home, fake) = (Home::new(), Fake::start());
    for id in ["a", "b"] {
        home.ended(id, AttemptState::Killed);
        fake.run(id, "RUNNING", 1_000, &[]);
    }
    (home, fake)
}

#[tokio::test]
async fn a_deleted_run_is_left_alone() {
    let (home, fake) = (Home::new(), Fake::start());
    home.ended("deleted", AttemptState::Killed);
    fake.run("deleted", "RUNNING", 1_000, &[]);
    fake.script.lock().unwrap().deleted.insert("deleted".into());

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert!(fake.updates().is_empty());
    assert_eq!(events, []);
}

#[tokio::test]
async fn a_run_id_mlflow_cannot_have_issued_is_left_out() {
    let (home, fake) = (Home::new(), Fake::start());
    let long = "x".repeat(65);
    for id in ["nul\0", &long, "", "two words", "a&run_id=b", "\u{e9}"] {
        home.ended(id, AttemptState::Killed);
    }
    let good = "0123456789abcdef0123456789abcdef";
    home.ended(good, AttemptState::Killed);
    fake.run(good, "RUNNING", 1_000, &[]);

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert_eq!(fake.script.lock().unwrap().gets, [good]);
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn an_unanswered_update_ends_the_round_and_is_recorded() {
    let (home, fake) = two_running();
    fake.script.lock().unwrap().hang_up_update = true;
    let mut reported = BTreeSet::new();

    let first = round(&home.0, &fake.url, &mut reported).await;

    assert_eq!(fake.requests(), 2, "one read and one update");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].reason, "mlflow_reconcile_failed");

    // The same run first again is already reported, and still ends the round.
    fake.script.lock().unwrap().updates.clear();
    fake.script.lock().unwrap().gets.clear();
    round(&home.0, &fake.url, &mut reported).await;

    assert_eq!(fake.requests(), 2);
}

#[tokio::test]
async fn an_update_refused_for_one_run_does_not_stop_the_others() {
    let (home, fake) = two_running();
    fake.script.lock().unwrap().update = Some((400, "no".into()));

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert_eq!(fake.updates().len(), 2);
    assert_eq!(events.len(), 2);
}

#[tokio::test]
async fn a_reply_over_the_size_limit_skips_only_that_run() {
    // Records are listed in no promised order: each of the two is the large one once.
    for (large, other) in [("a", "b"), ("b", "a")] {
        let (home, fake) = two_running();
        fake.script.lock().unwrap().huge.insert(large.into());

        let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

        assert_eq!(fake.script.lock().unwrap().gets.len(), 2, "{large}");
        assert_eq!(fake.updates().len(), 1, "{large}");
        assert_eq!(fake.updates()[0]["run_id"], other);
        assert_eq!(events.len(), 1, "{large}");
    }
}

#[tokio::test]
async fn an_oversized_update_reply_is_not_a_confirmation() {
    let (home, fake) = two_running();
    let padding = " ".repeat(17 * 1024 * 1024);
    fake.script.lock().unwrap().update = Some((200, padding));

    let events = round(&home.0, &fake.url, &mut BTreeSet::new()).await;

    assert_eq!(fake.updates().len(), 2, "the other run is still tried");
    assert!(events.iter().all(|e| e.reason == "mlflow_reconcile_failed"));
    assert!(events[0].details.contains("size limit"));
}

#[tokio::test]
async fn the_fake_answers_only_the_real_routes() {
    let fake = Fake::start();
    fake.run("r", "RUNNING", 1, &[]);
    for (method, path) in [
        ("POST", "runs/get?run_id=r"),
        ("GET", "runs/update"),
        ("POST", "runs/delete"),
    ] {
        let url = format!("{}/api/2.0/mlflow/{path}", fake.url);
        let out = crate::services::process::external_command("curl")
            .unwrap()
            .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", "-X", method])
            .args(["-d", r#"{"run_id":"r","status":"KILLED"}"#, &url])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "404",
            "{method} {path}"
        );
    }
    assert_eq!(fake.requests(), 0);
}
