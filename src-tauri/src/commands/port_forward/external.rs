//! Port-forwards this app does not track: left by a crash, or started by `make forward` or a
//! shell. Their command line is the only record of where they lead (#387).
//!
//! Read with `ps`, not `pgrep`: `pgrep -f "--context …"` takes the pattern as an option on
//! macOS and fails, and a regular expression cannot tell context `a` from `a.b`.
use super::JOBS;
use crate::services::bounded::{run, RunError};
use crate::services::ports;
use crate::services::process::external_command;
use std::time::Duration;

#[derive(Debug, Default, PartialEq)]
pub(super) struct KubectlForward {
    /// `None` when the command line does not settle which cluster it is.
    pub context: Option<String>,
    pub namespace: Option<String>,
    /// (port registry key, host port)
    pub ports: Vec<(&'static str, u16)>,
    /// Only what the app and `make forward` write: the sole shape the app may end.
    plain: bool,
}

/// `None` for anything that is not a `kubectl port-forward` to one of our services.
pub(super) fn parse(command: &str) -> Option<KubectlForward> {
    let mut words = command.split_whitespace().peekable();
    if words.next()?.rsplit('/').next()? != "kubectl" {
        return None;
    }
    let mut found = KubectlForward {
        plain: true,
        ..Default::default()
    };
    let (mut forwarding, mut service, mut other_cluster) = (false, None, false);
    let mut pairs = Vec::new();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with('-') => (flag, Some(value)),
            _ => (word, None),
        };
        let mut value = || {
            inline
                .map(str::to_string)
                .or_else(|| words.next().map(str::to_string))
        };
        match flag {
            "--context" => {
                found.context = value();
                // A name with spaces cannot be told apart from what follows it.
                if words
                    .peek()
                    .is_some_and(|next| !next.starts_with('-') && *next != "port-forward")
                {
                    other_cluster = true;
                }
            }
            "-n" | "--namespace" => found.namespace = value(),
            "--kubeconfig" | "--cluster" | "--server" | "-s" => {
                value();
                other_cluster = true;
            }
            "--address" => {
                let address = value()?;
                if !["127.0.0.1", "localhost", "0.0.0.0"]
                    .iter()
                    .any(|local| address.split(',').any(|a| a == *local))
                {
                    return None;
                }
                found.plain = false;
            }
            "port-forward" => forwarding = true,
            _ if flag.starts_with('-') => found.plain = false,
            _ if forwarding && service.is_none() => {
                if let Some(name) = word.strip_prefix("svc/") {
                    service = Some(name.to_string());
                } else if let Some(name) = word.strip_prefix("service/") {
                    service = Some(name.to_string());
                    found.plain = false;
                }
            }
            _ if forwarding => {
                let (host, cluster) = word.split_once(':').unwrap_or((word, word));
                match (host.parse::<u16>(), cluster.parse::<u16>()) {
                    (Ok(host), Ok(cluster)) => pairs.push((host, cluster)),
                    _ => found.plain = false,
                }
            }
            _ => {}
        }
    }
    let service = service?;
    for (host, cluster) in pairs {
        match JOBS.iter().find(|(_, name, _, port)| {
            name.strip_prefix("svc/") == Some(service.as_str()) && *port == cluster
        }) {
            Some((key, ..)) => found.ports.push((key, host)),
            None => found.plain = false,
        }
    }
    if other_cluster {
        found.context = None;
        found.plain = false;
    }
    (!found.ports.is_empty()).then_some(found)
}

/// (pid, command line) of every process.
pub(super) async fn processes() -> Result<Vec<(i32, String)>, String> {
    processes_with(external_command("ps")?, PS_LIMIT).await
}

const PS_LIMIT: Duration = Duration::from_secs(10);

async fn processes_with(
    mut ps: tokio::process::Command,
    limit: Duration,
) -> Result<Vec<(i32, String)>, String> {
    ps.args(["-axww", "-o", "pid=,command="]);
    let output = run(ps, None, limit).await.map_err(|e| match e {
        RunError::Io(e) => format!("failed to list processes: {e}"),
        RunError::TimedOut { limit, .. } => format!(
            "failed to list processes: ps did not answer within {} s",
            limit.as_secs()
        ),
    })?;
    if !output.status.success() {
        return Err(format!(
            "failed to list processes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, command.trim_start().to_string()))
        })
        .collect())
}

/// Whether the app may end it for `context`: it names exactly that context, goes to the
/// namespace the app would use, and every port pair is one the app itself could have chosen.
/// A forward on a port of the user's own choosing was started for something else.
fn replaceable(forward: &KubectlForward, context: &str, namespace: &str) -> bool {
    forward.plain
        && forward.context.as_deref() == Some(context)
        && forward.ports.iter().all(|(key, host)| {
            let namespace = if *key == "kagent-ui" {
                "kagent"
            } else {
                namespace
            };
            forward.namespace.as_deref() == Some(namespace)
                && ports::SPECS
                    .iter()
                    .any(|s| s.key == *key && (s.preferred..=s.range_end).contains(host))
        })
}

/// The untracked forwards among `processes` whose command line allows ending them. Whether the
/// process may be signaled is `owner::end_owned`'s to say.
pub(super) fn candidates<'a>(
    processes: &'a [(i32, String)],
    context: &str,
    namespace: &str,
    tracked: &[u32],
) -> Vec<(i32, &'a str)> {
    processes
        .iter()
        .filter(|(pid, _)| !tracked.contains(&(*pid as u32)))
        .filter(|(_, command)| parse(command).is_some_and(|f| replaceable(&f, context, namespace)))
        .map(|(pid, command)| (*pid, command.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command lines of `make forward`, read from the Makefile with `context` filled in.
    fn make_forward(context: &str) -> Vec<String> {
        let plain = format!("kubectl --context {context}");
        include_str!("../../../../Makefile")
            .lines()
            .filter(|l| l.starts_with("\tnohup ") && l.contains("port-forward"))
            .map(|l| {
                l.trim_start_matches("\tnohup ")
                    .split(" >")
                    .next()
                    .unwrap()
                    .replace("$(KUBECTL_CTX)", &plain)
                    .replace("$(KUBECTL)", &format!("{plain} -n default"))
            })
            .collect()
    }

    fn listing(commands: &[String]) -> Vec<(i32, String)> {
        (100..).zip(commands.iter().cloned()).collect()
    }

    /// Nothing is signaled: these are only selected.
    fn reaped(commands: &[String], context: &str, namespace: &str) -> Vec<i32> {
        candidates(&listing(commands), context, namespace, &[])
            .into_iter()
            .map(|(pid, _)| pid)
            .collect()
    }

    fn app(context: &str, rest: &str) -> String {
        format!("/opt/homebrew/bin/kubectl --context {context} port-forward {rest}")
    }

    #[test]
    fn what_the_app_and_make_forward_start_is_replaced() {
        let make = make_forward("c");
        assert_eq!(make.len(), 4, "{make:?}");
        assert_eq!(reaped(&make, "c", "default"), [100, 101, 102, 103]);
        let own = [app("c", "-n default svc/seaweedfs 8334:8333")];
        assert_eq!(reaped(&own, "c", "default"), [100]);
    }

    #[test]
    fn forwards_started_for_something_else_are_left_alone() {
        for command in [
            // A port of the user's own choosing.
            app("c", "-n default svc/mlflow 15000:5000"),
            // Another namespace: another project's service of the same name.
            app("c", "-n other svc/mlflow 5001:5000"),
            app("c", "svc/mlflow 5001:5000"),
            app("c", "-n default svc/mlflow 5001:80"),
            app("c", "-n default svc/seaweedfs 8333:8333 9333:9333"),
            app("c", "-n default svc/postgres 5001:5000"),
            app("c", "-n default pod/mlflow 5001:5000"),
            app("c", "-n default service/mlflow 5001:5000"),
            app("c", "-n default --address 0.0.0.0 svc/mlflow 5001:5000"),
            app(
                "c",
                "-n default --pod-running-timeout=5m svc/mlflow 5001:5000",
            ),
            app(
                "c --kubeconfig /tmp/other",
                "-n default svc/mlflow 5001:5000",
            ),
            app("c --cluster other", "-n default svc/mlflow 5001:5000"),
            "kubectl -n default port-forward svc/mlflow 5001:5000".to_string(),
            "bash -c kubectl --context c -n default port-forward svc/mlflow 5001:5000".to_string(),
        ] {
            assert_eq!(
                reaped(std::slice::from_ref(&command), "c", "default"),
                Vec::<i32>::new(),
                "{command}"
            );
        }
    }

    #[test]
    fn only_exactly_the_named_context_matches() {
        let commands: Vec<String> = ["a", "a.b", "a-2", "aXb", "x/a", "a+"]
            .iter()
            .map(|c| app(c, "-n default svc/mlflow 5001:5000"))
            .collect();
        for (index, context) in ["a", "a.b", "a-2", "aXb", "x/a", "a+"].iter().enumerate() {
            assert_eq!(
                reaped(&commands, context, "default"),
                [100 + index as i32],
                "{context}"
            );
        }
        assert!(reaped(&commands, "a.", "default").is_empty());
        assert!(reaped(&commands, ".*", "default").is_empty());
    }

    #[test]
    fn a_tracked_child_is_not_reaped() {
        let commands = [app("c", "-n default svc/mlflow 5001:5000")];
        assert!(candidates(&listing(&commands), "c", "default", &[100]).is_empty());
    }

    #[test]
    fn a_command_line_that_does_not_settle_the_cluster_has_no_context() {
        let context = |command: &str| parse(command).expect(command).context;
        let rest = "port-forward -n default svc/mlflow 5001:5000";
        assert_eq!(
            context(&format!("kubectl --context=c {rest}")).as_deref(),
            Some("c")
        );
        assert_eq!(
            context(&format!("kubectl --context c {rest}")).as_deref(),
            Some("c")
        );
        for flags in [
            "",
            "--context my cluster ",
            "--context c --kubeconfig=/k ",
            "--context c --server https://h ",
            "--context c -s https://h ",
        ] {
            assert_eq!(context(&format!("kubectl {flags}{rest}")), None, "{flags}");
        }
    }

    #[test]
    fn unrelated_processes_are_not_forwards() {
        for command in [
            "kubectl --context c get svc mlflow",
            "kubectl --context c port-forward svc/postgres 5432:5432",
            "kubectl --context c port-forward --address 10.0.0.2 svc/mlflow 5001:5000",
            "/usr/bin/ssh -L 5001:localhost:5000 host",
            "kubefwd --context c port-forward -n default svc/mlflow 5001:5000",
        ] {
            assert_eq!(parse(command), None, "{command}");
        }
    }

    /// Reads the real process list and signals nothing: the fault was that nothing was found.
    #[tokio::test]
    async fn the_process_list_shows_a_command_line_with_its_options() {
        let name = format!("km387-only-{}", std::process::id());
        let child = tokio::process::Command::new("/bin/sh")
            // The builtin `read` waits without a child of its own to leave behind.
            .args(["-c", "read line", "stand-in", "--context", &name])
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;

        let found = processes().await.expect("process list");

        assert!(found
            .iter()
            .any(|(p, c)| *p == pid && c.ends_with(&format!("stand-in --context {name}"))));
    }

    /// #412: every forward read starts with `ps`.
    #[tokio::test]
    async fn a_process_list_that_does_not_answer_is_an_error() {
        use crate::services::bounded::tests::StandIn;
        use crate::test_wait::HANG_LIMIT;
        let stand = StandIn::new("exec sleep 300");
        let ps = crate::services::process::external_command_at(&stand.0.join("kubectl"), None);
        let listed = processes_with(ps, Duration::from_millis(200));
        let listed = tokio::time::timeout(HANG_LIMIT, listed).await;
        let why = listed.expect("never returned").expect_err("cut");
        assert!(why.contains("did not answer"), "{why}");
    }
}
