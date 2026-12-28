//! #387: a forward belongs to the context it was started with, and is accepted only on its own
//! child's word. Every forward here is a shell stand-in and every probe a closure: no kubectl,
//! cluster or network request.
use std::collections::HashSet;
use std::future::Future;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use tokio::process::{Child, Command};

use super::*;
use crate::services::process::{child_state, pid_is_alive, ChildState};
use crate::test_wait::{eventually, HANG_LIMIT};

/// Says what kubectl says once it listens, then stays.
const UP: &str = "echo \"Forwarding from 127.0.0.1:$0 -> 8080\"; exec sleep 300";

/// Without `kill_on_drop`, like the real forwards: a dropped one keeps running.
fn stand_in(script: &str, port: u16) -> Child {
    Command::new("/bin/sh")
        .args(["-c", script, &port.to_string()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn stand-in")
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .expect("bind")
        .local_addr()
        .expect("local address")
        .port()
}

fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Kills the process and waits until it is a zombie or gone, without reaping it.
fn kill_and_see_it_exit(pid: u32) {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    crate::test_wait::wait_for("the stand-in exits", || {
        matches!(
            child_state(pid),
            ChildState::Exited(_) | ChildState::NotOurs
        )
        .then_some(())
    });
}

async fn gone(pid: u32) {
    eventually("the process ends", || (!pid_is_alive(pid)).then_some(())).await;
}

/// A dashboard forward as a proven start leaves it.
fn put_job(state: &PortForwardState, key: &'static str, context: &str, ns: &str) -> u32 {
    let child = stand_in("exec sleep 300", 0);
    let pid = child.id().expect("pid");
    let forward = Forward {
        context: context.into(),
        namespace: ns.into(),
        port: job_port(),
        child,
        proven: true,
    };
    state.jobs.lock().unwrap().insert(key, forward);
    pid
}

/// The port every put dashboard forward records. Nothing binds it.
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
        self.0.end_all();
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Started {
    context: String,
    namespace: String,
    service: String,
    port: u16,
    pid: u32,
}

struct Cluster {
    script: &'static str,
    deaf: Mutex<HashSet<u16>>,
    /// Ports "bound" by the stand-ins, so that the next choice skips them.
    bound: Mutex<Vec<TcpListener>>,
    started: Arc<Mutex<Vec<Started>>>,
}

impl Default for Cluster {
    fn default() -> Self {
        Self {
            script: UP,
            deaf: Default::default(),
            bound: Default::default(),
            started: Default::default(),
        }
    }
}

impl Cluster {
    fn spawn(&self, context: &str, ns: &str, service: &str, port: u16) -> Result<Child, String> {
        let child = stand_in(self.script, port);
        self.started.lock().unwrap().push(Started {
            context: context.into(),
            namespace: ns.into(),
            service: service.into(),
            port,
            pid: child.id().expect("pid"),
        });
        Ok(child)
    }

    /// The probe. Binds as kubectl does, only after the readiness line.
    async fn answers(&self, port: u16) -> bool {
        tokio::task::yield_now().await;
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            self.bound.lock().unwrap().push(listener);
        }
        !self.deaf.lock().unwrap().contains(&port)
    }

    /// Opens the kagent UI of `context`, choosing from `range`.
    async fn open_in(
        &self,
        state: &PortForwardState,
        context: &str,
        range: (u16, u16),
    ) -> Result<String, String> {
        kagent_ui_url(
            state,
            context.to_string(),
            range,
            HANG_LIMIT,
            |port| self.answers(port),
            |context, port| self.spawn(context, "kagent", "svc/kagent-ui", port),
        )
        .await
    }

    async fn open(&self, state: &PortForwardState, context: &str) -> String {
        let port = free_port();
        // A range: another test may take the port between here and the check.
        self.open_in(state, context, (port, port.saturating_add(20)))
            .await
            .expect("kagent UI URL")
    }

    fn start<'a>(
        &'a self,
        state: &'a PortForwardState,
        context: &'a str,
        namespace: &'a str,
    ) -> impl Future<Output = Result<Launched, String>> + 'a {
        launch_dashboard(
            state,
            context,
            namespace,
            async { Ok(()) },
            |_| Ok(free_port()),
            |context, ns, service, port, _| self.spawn(context, ns, service, port),
            |port| self.answers(port),
            HANG_LIMIT,
        )
    }

    fn started(&self) -> Vec<Started> {
        self.started.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_forward_of_the_previous_target_is_not_the_new_targets() {
    let (state, cluster) = (State::default(), Cluster::default());
    put_job(&state, "kagent-ui", "a", "kagent");

    // The dashboard forwards go to a; b is what was saved and asked for.
    let opened = cluster.open(&state, "b").await;

    let started = cluster.started();
    assert_eq!(started.len(), 1, "no forward was started for b");
    assert_eq!(started[0].context, "b");
    assert_eq!(opened, url(started[0].port));
}

#[tokio::test]
async fn a_live_forward_of_the_requested_context_is_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    put_job(&state, "kagent-ui", "a", "kagent");

    assert_eq!(cluster.open(&state, "a").await, url(job_port()));
    assert!(cluster.started().is_empty());
}

#[tokio::test]
async fn a_dead_job_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "kagent-ui", "a", "kagent");
    kill_and_see_it_exit(job);

    cluster.open(&state, "a").await;

    assert_eq!(cluster.started().len(), 1);
}

#[tokio::test]
async fn a_job_that_dies_while_it_is_probed_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "kagent-ui", "a", "kagent");
    let port = free_port();

    let opened = kagent_ui_url(
        &state,
        "a".into(),
        (port, port.saturating_add(20)),
        HANG_LIMIT,
        |port| {
            if port == job_port() {
                kill_and_see_it_exit(job);
            }
            async { true }
        },
        |context, port| cluster.spawn(context, "kagent", "svc/kagent-ui", port),
    )
    .await
    .expect("kagent UI URL");

    assert_eq!(opened, url(cluster.started()[0].port));
}

#[tokio::test]
async fn a_job_that_does_not_answer_is_not_reused_and_not_killed() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "kagent-ui", "a", "kagent");
    cluster.deaf.lock().unwrap().insert(job_port());

    let opened = cluster.open(&state, "a").await;

    assert_eq!(cluster.started().len(), 1);
    assert_eq!(opened, url(cluster.started()[0].port));
    assert!(pid_is_alive(job), "the user's forward was ended");
}

#[tokio::test]
async fn two_contexts_keep_their_own_forwards() {
    let (state, cluster) = (State::default(), Cluster::default());

    let a = cluster.open(&state, "a").await;
    let b = cluster.open(&state, "b").await;

    assert_ne!(a, b);
    assert_eq!(cluster.open(&state, "a").await, a);
    assert_eq!(cluster.open(&state, "b").await, b);
    assert_eq!(cluster.started().len(), 2);
}

#[tokio::test]
async fn two_contexts_opened_together_get_two_ports() {
    let (state, cluster) = (State::default(), Cluster::default());
    let port = free_port();
    let range = (port, port.saturating_add(20));

    let (a, b) = tokio::join!(
        cluster.open_in(&state, "a", range),
        cluster.open_in(&state, "b", range)
    );

    assert_ne!(a.unwrap(), b.unwrap());
}

#[tokio::test]
async fn one_context_opened_twice_together_gets_one_forward() {
    let (state, cluster) = (State::default(), Cluster::default());
    let port = free_port();
    let range = (port, port.saturating_add(20));

    let (first, second) = tokio::join!(
        cluster.open_in(&state, "a", range),
        cluster.open_in(&state, "a", range)
    );

    assert_eq!(first.unwrap(), second.unwrap());
    assert_eq!(cluster.started().len(), 1);
}

#[tokio::test]
async fn a_temporary_forward_that_died_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    cluster.open(&state, "b").await;
    kill_and_see_it_exit(cluster.started()[0].pid);

    cluster.open(&state, "b").await;

    assert_eq!(cluster.started().len(), 2);
}

#[tokio::test]
async fn an_unanswering_temporary_forward_is_killed_when_replaced() {
    let (state, cluster) = (State::default(), Cluster::default());
    cluster.open(&state, "b").await;
    let old = cluster.started()[0].clone();
    cluster.deaf.lock().unwrap().insert(old.port);
    let _left = Kill(old.pid);

    cluster.open(&state, "b").await;

    gone(old.pid).await;
}

/// The reproduction of the approval review: the port answers, but this child is not why.
#[tokio::test]
async fn an_answering_port_does_not_make_up_for_a_child_that_said_nothing() {
    for script in [
        "exit 1",
        "echo \"Forwarding from [::1]:$0 -> 8080\"; exit 0",
        "echo \"Forwarding from 127.0.0.1:1$0 -> 8080\"; exit 0",
    ] {
        let state = State::default();
        let cluster = Cluster {
            script,
            ..Default::default()
        };
        let port = free_port();
        let got = cluster
            .open_in(&state, "a", (port, port.saturating_add(20)))
            .await;
        assert!(got.is_err(), "{script}: {got:?}");
        assert!(state.kagent_ui.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_child_that_dies_after_saying_it_forwards_is_not_accepted() {
    let (state, cluster) = (State::default(), Cluster::default());
    let port = free_port();

    let got = kagent_ui_url(
        &state,
        "a".into(),
        (port, port.saturating_add(20)),
        HANG_LIMIT,
        |_| {
            kill_and_see_it_exit(cluster.started()[0].pid);
            async { true }
        },
        |context, port| cluster.spawn(context, "kagent", "svc/kagent-ui", port),
    )
    .await;

    assert!(got.unwrap_err().contains("the process ended"));
    assert!(state.kagent_ui.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_forward_whose_port_does_not_answer_is_ended() {
    let (state, cluster) = (State::default(), Cluster::default());
    let port = free_port();
    // A range: a child of another test can inherit a socket and keep one port taken.
    let range = (port, port.saturating_add(20));
    cluster.deaf.lock().unwrap().extend(range.0..=range.1);

    let got = cluster.open_in(&state, "a", range).await;

    assert!(got.unwrap_err().contains("does not answer"));
    gone(cluster.started()[0].pid).await;
}

#[tokio::test]
async fn a_temporary_forward_that_dies_while_it_is_probed_is_not_reused() {
    let (state, cluster) = (State::default(), Cluster::default());
    cluster.open(&state, "a").await;
    let old = cluster.started()[0].clone();
    let port = free_port();

    let opened = kagent_ui_url(
        &state,
        "a".into(),
        (port, port.saturating_add(20)),
        HANG_LIMIT,
        |port| {
            if port == old.port {
                kill_and_see_it_exit(old.pid);
            }
            async { true }
        },
        |context, port| cluster.spawn(context, "kagent", "svc/kagent-ui", port),
    )
    .await
    .expect("kagent UI URL");

    assert_eq!(cluster.started().len(), 2);
    assert_eq!(opened, url(cluster.started()[1].port));
}

#[tokio::test]
async fn a_start_ends_forwards_that_do_not_answer_or_die_while_probed() {
    let state = State::default();
    let cluster = Cluster::default();
    let launched = launch_dashboard(
        &state,
        "a",
        "ns",
        async { Ok(()) },
        |_| Ok(free_port()),
        |context, ns, service, port, _| cluster.spawn(context, ns, service, port),
        |port| {
            let started = cluster.started();
            let this = started.iter().find(|s| s.port == port).expect("started");
            // The first is deaf, the second dies under the probe.
            if this == &started[1] {
                kill_and_see_it_exit(this.pid);
            }
            let answer = this != &started[0];
            async move { answer }
        },
        HANG_LIMIT,
    )
    .await
    .expect("start");

    let reasons: Vec<&str> = launched.failed.iter().map(|f| f.2.as_str()).collect();
    assert_eq!(reasons, ["the port does not answer", "the process ended"]);
    assert_eq!(state.jobs.lock().unwrap().len(), JOBS.len() - 2);
    for started in &cluster.started()[..2] {
        gone(started.pid).await;
    }
}

#[tokio::test]
async fn a_child_that_never_says_it_is_ended_after_the_limit() {
    let state = State::default();
    let cluster = Cluster {
        script: "exec sleep 300",
        ..Default::default()
    };
    let port = free_port();

    let got = kagent_ui_url(
        &state,
        "a".into(),
        (port, port.saturating_add(20)),
        Duration::from_millis(50),
        |_| async { true },
        |context, port| cluster.spawn(context, "kagent", "svc/kagent-ui", port),
    )
    .await;

    assert!(got.unwrap_err().contains("no 'Forwarding from' line"));
    gone(cluster.started()[0].pid).await;
}

#[tokio::test]
async fn the_reason_on_stderr_is_reported() {
    let state = State::default();
    let cluster = Cluster {
        script: "echo 'unable to listen on port' >&2; exit 1",
        ..Default::default()
    };
    let port = free_port();
    let got = cluster
        .open_in(&state, "a", (port, port.saturating_add(20)))
        .await;
    assert!(got.unwrap_err().contains("unable to listen on port"));
}

#[tokio::test]
async fn the_output_is_read_for_as_long_as_the_child_writes() {
    let port = free_port();
    // More than a pipe holds, on both streams: the child ends only if both are drained.
    let mut child = stand_in(
        "echo \"Forwarding from 127.0.0.1:$0 -> 8080\"; \
         head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2",
        port,
    );
    let _left = Kill(child.id().unwrap());

    proof::watch(&mut child, port)
        .wait(HANG_LIMIT)
        .await
        .expect("ready");

    let status = eventually("the child writes everything and ends", || {
        child.try_wait().unwrap()
    })
    .await;
    assert!(status.success(), "{status:?}");
}

#[tokio::test]
async fn a_start_records_the_context_and_namespaces_it_used() {
    let (state, cluster) = (State::default(), Cluster::default());

    let launched = cluster.start(&state, "ctx", "ns").await.expect("start");

    assert!(launched.failed.is_empty(), "{:?}", launched.failed);
    let mut jobs = state.jobs.lock().unwrap();
    assert_eq!(jobs.len(), JOBS.len());
    for started in cluster.started() {
        let (key, ..) = JOBS
            .iter()
            .find(|j| jobs.get(j.0).is_some_and(|f| f.port == started.port))
            .expect("tracked");
        let forward = jobs.get_mut(key).unwrap();
        let namespace = if *key == "kagent-ui" { "kagent" } else { "ns" };
        assert_eq!((&*forward.context, &*forward.namespace), ("ctx", namespace));
        assert_eq!((&*started.context, &*started.namespace), ("ctx", namespace));
        assert!(forward.proven && forward.alive(), "{key}");
    }
}

#[tokio::test]
async fn a_start_keeps_no_forward_that_did_not_prove_itself() {
    let state = State::default();
    let cluster = Cluster {
        script: "exit 1",
        ..Default::default()
    };

    let launched = cluster.start(&state, "a", "ns").await.expect("start");

    assert_eq!(launched.failed.len(), JOBS.len());
    assert!(state.jobs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn overlapping_starts_leave_no_child_that_nothing_tracks() {
    let (state, cluster) = (State::default(), Cluster::default());

    let (first, second) = tokio::join!(
        cluster.start(&state, "a", "ns"),
        cluster.start(&state, "b", "ns")
    );
    first.expect("first");
    second.expect("second");

    let tracked = state.tracked_pids().unwrap();
    assert_eq!(cluster.started().len(), 2 * JOBS.len());
    for started in cluster.started() {
        let _left = Kill(started.pid);
        assert!(
            tracked.contains(&started.pid) || !pid_is_alive(started.pid),
            "{started:?} runs untracked"
        );
    }
}

#[tokio::test]
async fn an_open_during_a_start_does_not_take_its_port() {
    let (state, cluster) = (State::default(), Cluster::default());
    let port = free_port();
    let range = (port, port.saturating_add(20));

    let start = launch_dashboard(
        &state,
        "a",
        "ns",
        async { Ok(()) },
        |key| {
            Ok(if key == "kagent-ui" {
                port
            } else {
                free_port()
            })
        },
        |context, ns, service, port, _| cluster.spawn(context, ns, service, port),
        |port| cluster.answers(port),
        HANG_LIMIT,
    );
    let (started, opened) = tokio::join!(start, cluster.open_in(&state, "b", range));
    started.expect("start");

    assert_ne!(opened.unwrap(), url(port));
}

#[tokio::test]
async fn stop_waits_for_a_start_in_progress() {
    let state = State::default();
    let starting = state.launch.lock().await;
    let mut stop = std::pin::pin!(stop_forwards(&state, async { Ok(0) }));
    tokio::select! {
        biased;
        _ = &mut stop => panic!("stopped while a start was in progress"),
        _ = tokio::task::yield_now() => {}
    }
    drop(starting);
    assert_eq!(stop.await, Ok((0, 0)));
}

#[tokio::test]
async fn stop_ends_the_forwards_of_every_context() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "mlflow", "a", "default");
    cluster.open(&state, "b").await;
    cluster.open(&state, "c").await;

    assert_eq!(stop_forwards(&state, async { Ok(0) }).await, Ok((3, 0)));

    assert!(!pid_is_alive(job));
    for started in cluster.started() {
        assert!(!pid_is_alive(started.pid));
    }
}

#[tokio::test]
async fn an_exit_of_the_app_ends_every_tracked_forward() {
    let (state, cluster) = (State::default(), Cluster::default());
    let job = put_job(&state, "mlflow", "a", "default");
    cluster.open(&state, "b").await;
    let temporary = cluster.started()[0].pid;
    let _left = (Kill(job), Kill(temporary));

    state.end_all();

    for pid in [job, temporary] {
        eventually("the forward is killed", || {
            matches!(
                child_state(pid),
                ChildState::Exited(_) | ChildState::NotOurs
            )
            .then_some(())
        })
        .await;
    }
}

/// The exit event cannot be raised without the app, so its wiring is read from the source.
#[test]
fn the_exit_event_ends_the_forwards() {
    let lib = include_str!("../../lib.rs");
    let exit = lib.split("tauri::RunEvent::Exit").nth(1).expect("exit arm");
    assert!(exit.contains("app.state::<PortForwardState>().end_all();"));
}

#[tokio::test]
async fn stop_keeps_the_lock_while_it_ends_untracked_forwards() {
    let state = State::default();
    let untracked = async {
        assert!(
            state.launch.try_lock().is_err(),
            "a forward can be started now"
        );
        Ok(2)
    };
    assert_eq!(stop_forwards(&state, untracked).await, Ok((0, 2)));
}

#[test]
fn stop_says_how_many_untracked_forwards_it_ended() {
    assert_eq!(
        stopped_message(3, 0),
        "Port forwarding stopped. (3 process(es) cleaned up)"
    );
    assert_eq!(
        stopped_message(3, 2),
        "Port forwarding stopped. (5 process(es) cleaned up) \
         (2 port-forward(s) this app did not track were ended)"
    );
}

/// Start with `ended` untracked forwards ended on the way.
async fn start_after(
    cluster: &Cluster,
    ended: usize,
    answer: bool,
    spawn_fails: bool,
) -> Result<String, String> {
    let state = State::default();
    start_dashboard(
        &state,
        "a",
        "ns",
        async { Ok(ended) },
        |key| Ok(ports::preferred_for(key)),
        |context, ns, service, port, _| {
            if spawn_fails {
                return Err("no kubectl".to_string());
            }
            cluster.spawn(context, ns, service, port)
        },
        |_| async move { answer },
        HANG_LIMIT,
    )
    .await
    .0
}

#[tokio::test]
async fn every_outcome_of_a_start_says_how_many_untracked_forwards_it_ended() {
    let note = " (2 port-forward(s) this app did not track were ended)";
    let cluster = Cluster::default();

    let started = start_after(&cluster, 2, true, false).await.unwrap();
    assert_eq!(started, format!("Port forwarding started.{note}"));
    for (answer, spawn_fails) in [(false, false), (true, true)] {
        let failed = start_after(&cluster, 2, answer, spawn_fails).await;
        assert!(failed.as_ref().unwrap_err().ends_with(note), "{failed:?}");
    }
    let none = start_after(&cluster, 0, true, false).await.unwrap();
    assert_eq!(none, "Port forwarding started.");
}

#[tokio::test]
async fn nothing_is_started_once_the_app_is_closing() {
    let (state, cluster) = (State::default(), Cluster::default());
    state.end_all();

    let port = free_port();
    let opened = cluster
        .open_in(&state, "a", (port, port.saturating_add(20)))
        .await;
    let started = cluster.start(&state, "a", "ns").await;

    assert!(opened.is_err() && started.is_err());
    assert!(cluster.started().is_empty());
}

#[tokio::test]
async fn a_child_is_started_and_tracked_under_the_lock_an_exit_takes() {
    let state = State::default();
    start_tracked(&state, &state.jobs, "mlflow", ("a", "ns", 1), || {
        assert!(
            state.jobs.try_lock().is_err(),
            "an exit would miss this child"
        );
        Ok(stand_in("exec sleep 300", 0))
    })
    .map(|_| ())
    .unwrap();
}

/// Kills the process if the test fails before ending it.
struct Kill(u32);

impl Drop for Kill {
    fn drop(&mut self) {
        if std::thread::panicking() && pid_is_alive(self.0) {
            unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
        }
    }
}
