//! #387: a forward belongs to the context it was started with. Every forward here is a
//! `sleep` stand-in and every probe a closure: no kubectl, cluster or network request.
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::process::{Child, Command};

use super::*;
use crate::services::process::pid_is_alive;
use crate::test_wait::eventually;

/// Without `kill_on_drop`, like the real forwards: a dropped one keeps running.
fn stand_in() -> Child {
    Command::new("/bin/sleep")
        .arg("300")
        .kill_on_drop(false)
        .spawn()
        .expect("spawn stand-in")
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("bind")
        .local_addr()
        .expect("local address")
        .port()
}

fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// A dashboard forward as `start_port_forward` leaves it.
fn put_job(state: &PortForwardState, key: &'static str, context: &str, ns: &str) -> u32 {
    let child = stand_in();
    let pid = child.id().expect("pid");
    let forward = Forward {
        context: context.into(),
        namespace: ns.into(),
        port: job_port(),
        child,
    };
    state.jobs.lock().unwrap().insert(key, forward);
    pid
}

/// The port every dashboard forward of these tests records. Nothing binds it.
fn job_port() -> u16 {
    static PORT: std::sync::LazyLock<u16> = std::sync::LazyLock::new(free_port);
    *PORT
}

/// Ends the stand-ins of one state when a test ends.
#[derive(Default)]
struct State(PortForwardState);

impl std::ops::Deref for State {
    type Target = PortForwardState;
    fn deref(&self) -> &PortForwardState {
        &self.0
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let jobs = self.0.jobs.get_mut().unwrap().values_mut();
        for forward in jobs.chain(self.0.kagent_ui.get_mut().unwrap().values_mut()) {
            let _ = forward.child.start_kill();
        }
    }
}

#[derive(Default)]
struct Cluster {
    deaf: Mutex<HashSet<u16>>,
    started: Arc<Mutex<Vec<(String, u16, u32)>>>,
}

impl Cluster {
    /// Opens the kagent UI of `requested`. The saved deploy target is not an input (#387).
    async fn open(&self, state: &PortForwardState, requested: &str) -> String {
        let port = free_port();
        let started = self.started.clone();
        kagent_ui_url(
            state,
            requested.to_string(),
            // A range: another test may take the port between here and the check.
            (port, port.saturating_add(20)),
            |port| {
                let answer = !self.deaf.lock().unwrap().contains(&port);
                async move { answer }
            },
            move |context, port| {
                let child = stand_in();
                let pid = child.id().expect("pid");
                started
                    .lock()
                    .unwrap()
                    .push((context.to_string(), port, pid));
                Ok(child)
            },
        )
        .await
        .expect("kagent UI URL")
    }

    fn started(&self) -> Vec<(String, u16, u32)> {
        self.started.lock().unwrap().clone()
    }
}

#[tokio::test(start_paused = true)]
async fn a_forward_of_the_previous_target_is_not_the_new_targets() {
    let (state, cluster) = (State::default(), Cluster::default());
    put_job(&state, "kagent-ui", "a", "kagent");

    // The dashboard forwards go to a; b is what was saved and asked for.
    let opened = cluster.open(&state, "b").await;

    let started = cluster.started();
    assert_eq!(started.len(), 1, "no forward was started for b");
    assert_eq!(started[0].0, "b");
    assert_eq!(opened, url(started[0].1));
}

#[tokio::test(start_paused = true)]
async fn a_live_forward_of_the_requested_context_is_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    put_job(&state, "kagent-ui", "a", "kagent");

    assert_eq!(cluster.open(&state, "a").await, url(job_port()));
    assert!(cluster.started().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_dead_job_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    put_job(&state, "kagent-ui", "a", "kagent");
    exit(&state, "kagent-ui").await;

    cluster.open(&state, "a").await;

    assert_eq!(cluster.started().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_does_not_answer_is_not_reused_and_not_killed() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "kagent-ui", "a", "kagent");
    cluster.deaf.lock().unwrap().insert(job_port());

    let opened = cluster.open(&state, "a").await;

    assert_eq!(cluster.started().len(), 1);
    assert_eq!(opened, url(cluster.started()[0].1));
    assert!(pid_is_alive(job), "the user's forward was ended");
}

#[tokio::test(start_paused = true)]
async fn two_contexts_keep_their_own_forwards() {
    let (state, cluster) = (State::default(), Cluster::default());

    let a = cluster.open(&state, "a").await;
    let b = cluster.open(&state, "b").await;

    assert_ne!(a, b);
    assert_eq!(cluster.open(&state, "a").await, a);
    assert_eq!(cluster.open(&state, "b").await, b);
    assert_eq!(cluster.started().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_dead_temporary_forward_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    cluster.open(&state, "b").await;
    let mut forward = state
        .kagent_ui
        .lock()
        .unwrap()
        .remove("b")
        .expect("forward");
    forward.child.kill().await.expect("kill");
    state.kagent_ui.lock().unwrap().insert("b".into(), forward);

    cluster.open(&state, "b").await;

    assert_eq!(cluster.started().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_unanswering_temporary_forward_is_killed_when_replaced() {
    let (state, cluster) = (State::default(), Cluster::default());
    cluster.open(&state, "b").await;
    let (_, old_port, old_pid) = cluster.started()[0].clone();
    cluster.deaf.lock().unwrap().insert(old_port);

    cluster.open(&state, "b").await;

    // Also ends it when the assertion below fails.
    let _left = Kill(old_pid);
    eventually("the replaced forward ends", || {
        (!pid_is_alive(old_pid)).then_some(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stop_ends_the_forwards_of_every_context() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "mlflow", "a", "default");
    cluster.open(&state, "b").await;
    cluster.open(&state, "c").await;

    assert_eq!(stop_tracked(&state).await.unwrap(), 3);

    assert!(!pid_is_alive(job));
    for (_, _, pid) in cluster.started() {
        assert!(!pid_is_alive(pid));
    }
}

struct Kill(u32);

impl Drop for Kill {
    fn drop(&mut self) {
        if std::thread::panicking() && pid_is_alive(self.0) {
            unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
        }
    }
}

async fn exit(state: &PortForwardState, key: &'static str) {
    let mut forward = state.jobs.lock().unwrap().remove(key).expect("job");
    forward.child.kill().await.expect("kill");
    state.jobs.lock().unwrap().insert(key, forward);
}

fn stale(service: &str, target: &str) -> StaleForward {
    StaleForward {
        service: service.into(),
        target: target.into(),
    }
}

#[tokio::test]
async fn only_live_forwards_elsewhere_are_stale() {
    let state = State::default();
    put_job(&state, "mlflow", "a", "default");
    put_job(&state, "kagent-ui", "a", "kagent");
    put_job(&state, "prefect", "a", "default");
    exit(&state, "prefect").await;

    assert_eq!(stale_forwards(&state, "a", "default").unwrap(), vec![]);
    assert_eq!(
        stale_forwards(&state, "b", "default").unwrap(),
        vec![stale("mlflow", "a"), stale("kagent-ui", "a")]
    );
    // Same cluster, other namespace: kagent has its own namespace and stays correct.
    assert_eq!(
        stale_forwards(&state, "a", "kubemetal").unwrap(),
        vec![stale("mlflow", "a/default")]
    );
}
