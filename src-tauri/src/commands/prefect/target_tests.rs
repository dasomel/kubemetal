//! D70: Prefect and MLflow are reached only when both forwards are the saved target's.
use super::*;
use crate::commands::port_forward::target::tests::{assert_refused, reading, Stub};

fn both(prefect: (&str, u16), mlflow: (&str, u16)) -> Reading {
    reading(&[
        ("prefect", prefect.0, prefect.1),
        ("mlflow", mlflow.0, mlflow.1),
    ])
}

#[test]
fn a_runner_needs_both_forwards_and_gets_their_ports() {
    let target = RunnerTarget::of(&both(("saved", 4207), ("saved", 5007))).unwrap();
    assert_eq!(target.prefect_api(), "http://127.0.0.1:4207/api");
    assert_eq!(target.mlflow.url, "http://127.0.0.1:5007");

    for state in ["other_target", "unknown"] {
        for (prefect, mlflow) in [(state, "saved"), ("saved", state)] {
            let error = RunnerTarget::of(&both((prefect, 1), (mlflow, 2))).unwrap_err();
            assert_refused(&error, state);
        }
    }
    let only = reading(&[("prefect", "saved", 1)]);
    assert_refused(&RunnerTarget::of(&only).unwrap_err(), "none");
}

#[tokio::test]
async fn an_evaluation_is_created_only_for_the_saved_target() {
    let stub = Stub::start();
    let port = stub.port;
    let parameters = || serde_json::json!({});
    for (state, prefect, mlflow) in [
        ("other_target", "other_target", "saved"),
        ("unknown", "saved", "unknown"),
    ] {
        let reading = both((prefect, port), (mlflow, port));
        let error = create_flow_run(&reading, None, parameters()).await;
        assert_refused(&error.unwrap_err(), state);
    }
    let none = create_flow_run(&reading(&[]), None, parameters()).await;
    assert_refused(&none.unwrap_err(), "none");

    // A runner started for other ports, or for another target, has to be restarted.
    let now = both(("saved", port), ("saved", port));
    let mut before = [
        RunnerTarget::of(&both(("saved", port), ("saved", 1))).unwrap(),
        RunnerTarget::of(&now).unwrap(),
    ];
    before[1].prefect.context = "old".into();
    for started in &before {
        let error = create_flow_run(&now, Some(started), parameters()).await;
        assert_refused(&error.unwrap_err(), "runner_stale");
    }
    assert_eq!(stub.requests(), Vec::<String>::new());

    let started = RunnerTarget::of(&now).unwrap();
    let run = create_flow_run(&now, Some(&started), parameters()).await;
    assert_eq!(run.as_deref(), Ok("run-1"));
    assert_eq!(
        stub.requests(),
        [
            "GET /api/deployments/name/evaluate/served-model",
            "POST /api/deployments/run-1/create_flow_run",
        ]
    );
}

#[tokio::test]
async fn another_clusters_runs_and_results_are_not_read() {
    let stub = Stub::start();
    let other = both(("other_target", stub.port), ("other_target", stub.port));
    // Refused, not empty: "none" would read as an answer.
    let runs = fetch_recent_flow_runs(&other).await.map(|r| r.len());
    assert_refused(&runs.unwrap_err(), "other_target");
    let results = eval_results_at(&other).await.map(|r| r.len());
    assert_refused(&results.unwrap_err(), "other_target");
    assert_eq!(stub.requests(), Vec::<String>::new());

    let saved = both(("saved", stub.port), ("saved", stub.port));
    fetch_recent_flow_runs(&saved).await.unwrap();
    eval_results_at(&saved).await.unwrap();
    assert_eq!(stub.requests().len(), 2);
}
