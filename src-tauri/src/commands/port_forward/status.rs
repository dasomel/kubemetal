//! #387: where each forwarded service leads, compared with the saved deploy target. Links,
//! health and credentials come from this; a default port with no forward behind it proves
//! nothing.
use tauri::State;

use super::{external, owner, PortForwardState, JOBS};
use crate::services::deploy_target::DeployTarget;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[cfg_attr(test, derive(specta::Type))]
pub struct ForwardStatus {
    /// The `JOBS` key.
    pub service: String,
    pub state: String, // "saved" | "other_target" | "unknown"
    /// The host port.
    pub port: u16,
    /// For `other_target`: the context; `context/namespace` when only the namespace differs.
    pub target: Option<String>,
    /// Started by this app session, so "stop forwarding" ends it.
    pub tracked: bool,
    /// The context and namespace the forward names, when it says both (backend only).
    #[serde(skip)]
    pub to: Option<(String, String)>,
}

/// Where a forward to `service` leads. `None` for what the forward did not say.
fn leads(
    service: &str,
    context: Option<&str>,
    namespace: Option<&str>,
    saved: (&str, &str),
) -> (&'static str, Option<String>) {
    let fixed = JOBS.iter().find(|j| j.0 == service).and_then(|j| j.2);
    let wanted = fixed.unwrap_or(saved.1);
    match (context, namespace) {
        (Some(context), _) if context != saved.0 => ("other_target", Some(context.into())),
        (Some(context), Some(namespace)) if namespace != wanted => {
            ("other_target", Some(format!("{context}/{namespace}")))
        }
        (Some(_), Some(_)) => ("saved", None),
        _ => ("unknown", None),
    }
}

/// One entry per service that has a forward: the one to the saved target if there is one.
pub(crate) fn forward_statuses(
    state: &PortForwardState,
    processes: &[(i32, String)],
    context: &str,
    namespace: &str,
    // Whether this pid was verified as the user's own kubectl listening on this port.
    holds: impl Fn(i32, u16) -> bool,
) -> Result<Vec<ForwardStatus>, String> {
    let saved = (context, namespace);
    let status =
        |service: &str, leads: (&str, Option<String>), to: Option<(&str, &str)>, port, tracked| {
            ForwardStatus {
                to: to.map(|(c, n)| (c.into(), n.into())),
                service: service.into(),
                state: leads.0.into(),
                port,
                target: leads.1,
                tracked,
            }
        };
    let mut found: Vec<ForwardStatus> = Vec::new();
    let mut pids = Vec::new();
    {
        let mut jobs = state.jobs.lock().map_err(|e| e.to_string())?;
        for (key, forward) in jobs.iter_mut() {
            pids.extend(forward.child.id());
            if forward.proven && forward.alive() {
                let at = leads(key, Some(&forward.context), Some(&forward.namespace), saved);
                let to = Some((&*forward.context, &*forward.namespace));
                found.push(status(key, at, to, forward.port, true));
            }
        }
    }
    {
        let mut temporary = state.kagent_ui.lock().map_err(|e| e.to_string())?;
        for forward in temporary.values_mut() {
            pids.extend(forward.child.id());
            // One for another context was asked for by name and is nobody's saved link.
            if forward.context == context && forward.proven && forward.alive() {
                let at = ("saved", None);
                let to = Some((&*forward.context, &*forward.namespace));
                found.push(status("kagent-ui", at, to, forward.port, true));
            }
        }
    }
    // A port a tracked child has said it holds is not anyone else's.
    let held: Vec<u16> = found.iter().map(|f| f.port).collect();
    let mut outside: Vec<(i32, ForwardStatus)> = Vec::new();
    for (pid, command) in processes {
        if pids.contains(&(*pid as u32)) {
            continue;
        }
        let Some(forward) = external::parse(command) else {
            continue;
        };
        for (key, port) in &forward.ports {
            if held.contains(port) {
                continue;
            }
            let at = leads(
                key,
                forward.context.as_deref(),
                forward.namespace.as_deref(),
                saved,
            );
            let to = forward.context.as_deref().zip(forward.namespace.as_deref());
            outside.push((*pid, status(key, at, to, *port, false)));
        }
    }
    // Two processes naming one port and different places: which one answers is not known.
    let claims = outside.clone();
    for (_, forward) in &mut outside {
        if claims.iter().any(|(_, c)| {
            c.port == forward.port && (&c.state, &c.target) != (&forward.state, &forward.target)
        }) {
            forward.state = "unknown".into();
            forward.target = None;
        }
    }
    found.extend(outside.into_iter().map(|(pid, mut forward)| {
        // A command line alone does not make links and credentials appear.
        if forward.state == "saved" && !holds(pid, forward.port) {
            forward.state = "unknown".into();
        }
        forward
    }));
    let rank = |f: &ForwardStatus| match (f.state.as_str(), f.tracked) {
        ("saved", true) => 0,
        ("saved", false) => 1,
        ("other_target", true) => 2,
        ("other_target", false) => 3,
        _ => 4,
    };
    Ok(JOBS
        .iter()
        .filter_map(|job| {
            found
                .iter()
                .filter(|f| f.service == job.0)
                .min_by_key(|f| (rank(f), f.port))
                .cloned()
        })
        .collect())
}

#[tauri::command]
pub async fn get_forwards(
    app: tauri::AppHandle,
    state: State<'_, PortForwardState>,
) -> Result<Vec<ForwardStatus>, String> {
    let target = crate::commands::deploy_target::load_deploy_target(&app)?;
    current(&target, &state).await
}

/// The forwards as judged against `target`.
pub(super) async fn current(
    target: &DeployTarget,
    state: &PortForwardState,
) -> Result<Vec<ForwardStatus>, String> {
    let processes = external::processes().await?;
    let tracked = state.tracked_pids()?;
    let me = owner::Me::this();
    let held = owner::verified(&processes, &target.context, &tracked, &me).await;
    forward_statuses(
        state,
        &processes,
        &target.context,
        &target.namespace,
        |pid, port| held.contains(&(pid, port)),
    )
}

#[cfg(test)]
mod tests {
    use super::super::Forward;
    use super::*;

    fn put(state: &PortForwardState, key: &'static str, context: &str, ns: &str, port: u16) -> u32 {
        let child = tokio::process::Command::new("/bin/sleep")
            .arg("300")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let forward = Forward {
            context: context.into(),
            namespace: ns.into(),
            port,
            child,
            proven: true,
        };
        state.jobs.lock().unwrap().insert(key, forward);
        pid
    }

    fn outside(rest: &str) -> String {
        format!("kubectl {rest}")
    }

    /// (service, state, port, target, tracked)
    type Row = (String, String, u16, Option<String>, bool);

    fn rows(
        state: &PortForwardState,
        commands: &[(i32, String)],
        context: &str,
        ns: &str,
    ) -> Vec<Row> {
        forward_statuses(state, commands, context, ns, |_, _| true)
            .unwrap()
            .into_iter()
            .map(|f| (f.service, f.state, f.port, f.target, f.tracked))
            .collect()
    }

    fn row(service: &str, state: &str, port: u16, target: Option<&str>, tracked: bool) -> Row {
        (
            service.into(),
            state.into(),
            port,
            target.map(Into::into),
            tracked,
        )
    }

    #[tokio::test]
    async fn tracked_forwards_are_judged_by_what_they_were_started_with() {
        let state = PortForwardState::default();
        put(&state, "mlflow", "a", "default", 1);
        put(&state, "kagent-ui", "a", "kagent", 2);

        assert_eq!(
            rows(&state, &[], "a", "default"),
            [
                row("mlflow", "saved", 1, None, true),
                row("kagent-ui", "saved", 2, None, true)
            ]
        );
        assert_eq!(
            rows(&state, &[], "b", "default"),
            [
                row("mlflow", "other_target", 1, Some("a"), true),
                row("kagent-ui", "other_target", 2, Some("a"), true)
            ]
        );
        // Same cluster, other namespace: kagent has its own namespace and stays correct.
        assert_eq!(
            rows(&state, &[], "a", "kubemetal"),
            [
                row("mlflow", "other_target", 1, Some("a/default"), true),
                row("kagent-ui", "saved", 2, None, true)
            ]
        );
    }

    #[tokio::test]
    async fn dead_and_unproven_children_are_not_forwards() {
        let state = PortForwardState::default();
        put(&state, "mlflow", "a", "default", 1);
        put(&state, "prefect", "a", "default", 2);
        state.jobs.lock().unwrap().get_mut("mlflow").unwrap().proven = false;
        let mut dead = state.jobs.lock().unwrap().remove("prefect").unwrap();
        dead.child.kill().await.unwrap();
        state.jobs.lock().unwrap().insert("prefect", dead);

        assert!(rows(&state, &[], "a", "default").is_empty());
    }

    #[tokio::test]
    async fn a_temporary_forward_serves_only_the_saved_targets_link() {
        let state = PortForwardState::default();
        put(&state, "kagent-ui", "a", "kagent", 2);
        let temporary = state.jobs.lock().unwrap().remove("kagent-ui").unwrap();
        state
            .kagent_ui
            .lock()
            .unwrap()
            .insert("a".into(), temporary);

        assert_eq!(
            rows(&state, &[], "a", "default"),
            [row("kagent-ui", "saved", 2, None, true)]
        );
        // The pipeline link of the saved target b must not become a's UI.
        assert!(rows(&state, &[], "b", "default").is_empty());
    }

    #[test]
    fn untracked_forwards_are_judged_by_their_command_line() {
        let state = PortForwardState::default();
        let commands = [
            (
                1,
                outside("--context a -n default port-forward svc/mlflow 5001:5000"),
            ),
            (
                2,
                outside("--context a.b -n default port-forward svc/seaweedfs 8333:8333"),
            ),
            (
                3,
                outside("-n default port-forward svc/seaweedfs 8888:8888"),
            ),
            (4, outside("--context a port-forward svc/prefect 4200:4200")),
        ];

        assert_eq!(
            rows(&state, &commands, "a", "default"),
            [
                row("mlflow", "saved", 5001, None, false),
                row("seaweedfs-s3", "other_target", 8333, Some("a.b"), false),
                row("seaweedfs-filer", "unknown", 8888, None, false),
                row("prefect", "unknown", 4200, None, false)
            ]
        );
    }

    #[tokio::test]
    async fn a_tracked_child_and_its_port_are_not_counted_twice() {
        let state = PortForwardState::default();
        let pid = put(&state, "mlflow", "a", "default", 5001) as i32;
        let commands = [
            (
                pid,
                outside("--context z -n default port-forward svc/prefect 4200:4200"),
            ),
            (
                -1,
                outside("--context z -n default port-forward svc/seaweedfs 5001:8333"),
            ),
        ];

        assert_eq!(
            rows(&state, &commands, "a", "default"),
            [row("mlflow", "saved", 5001, None, true)]
        );
    }

    #[test]
    fn two_claims_on_one_port_leave_it_unknown() {
        let state = PortForwardState::default();
        let claim = |pid, context: &str| {
            let rest = "-n default port-forward svc/mlflow 5001:5000";
            (pid, outside(&format!("--context {context} {rest}")))
        };

        assert_eq!(
            rows(&state, &[claim(1, "a"), claim(2, "b")], "a", "default"),
            [row("mlflow", "unknown", 5001, None, false)]
        );
    }

    #[tokio::test]
    async fn the_forward_to_the_saved_target_is_the_one_shown() {
        let state = PortForwardState::default();
        put(&state, "mlflow", "old", "default", 5001);
        let commands = [(
            -1,
            outside("--context a -n default port-forward svc/mlflow 5002:5000"),
        )];

        assert_eq!(
            rows(&state, &commands, "a", "default"),
            [row("mlflow", "saved", 5002, None, false)]
        );
    }

    #[test]
    fn an_unverified_untracked_forward_is_not_the_saved_targets() {
        let state = PortForwardState::default();
        let claim = |pid, context: &str, port: u16| {
            let rest = "-n default port-forward svc/mlflow";
            (
                pid,
                outside(&format!("--context {context} {rest} {port}:5000")),
            )
        };
        let shown = |commands: &[(i32, String)], holds: i32| -> Vec<(String, u16)> {
            forward_statuses(&state, commands, "a", "default", |pid, _| pid == holds)
                .unwrap()
                .into_iter()
                .map(|f| (f.state, f.port))
                .collect()
        };

        assert_eq!(shown(&[claim(1, "a", 5001)], 0), [("unknown".into(), 5001)]);
        assert_eq!(shown(&[claim(1, "a", 5001)], 1), [("saved".into(), 5001)]);
        // Another target's forward needs no proof to be reported.
        assert_eq!(
            shown(&[claim(1, "b", 5001)], 0),
            [("other_target".into(), 5001)]
        );
        // The verified one is shown, not the lower port that is only claimed.
        assert_eq!(
            shown(&[claim(1, "a", 5001), claim(2, "a", 5002)], 2),
            [("saved".into(), 5002)]
        );
    }
}
