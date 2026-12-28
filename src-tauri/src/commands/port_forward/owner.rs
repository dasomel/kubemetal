//! #387: a command line is only what a process says about itself. Before an untracked forward
//! is believed to lead to the saved target, or is signaled, the process behind it is checked.
//! Whatever cannot be read counts against it.
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use super::external;
use crate::services::process::{executable_name, external_command};

/// How long `lsof` gets for one process and port.
const LSOF_LIMIT: Duration = Duration::from_secs(3);

/// What a forward's process is compared with.
#[derive(Clone)]
pub(super) struct Me {
    pid: u32,
    uid: u32,
    /// The kubeconfig this app's own `kubectl` reads.
    kubeconfig: PathBuf,
}

impl Me {
    pub(super) fn this() -> Self {
        Self {
            pid: std::process::id(),
            uid: unsafe { libc::getuid() },
            kubeconfig: kubeconfig(std::env::var_os("KUBECONFIG")),
        }
    }
}

/// `KUBECONFIG` as `kubectl` takes it: unset or empty is `~/.kube/config`.
fn kubeconfig(value: Option<OsString>) -> PathBuf {
    value.filter(|v| !v.is_empty()).map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".kube/config"),
        PathBuf::from,
    )
}

/// A process as the kernel knows it. The pid alone can be given to another one later.
#[derive(Clone, Copy)]
pub(super) struct Process {
    pid: i32,
    uid: u32,
    parent: u32,
    /// (seconds, microseconds)
    started: (u64, u64),
}

fn process(pid: i32) -> Option<Process> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let info_ptr = std::ptr::addr_of_mut!(info).cast();
    let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info_ptr, size) };
    (read == size).then_some(Process {
        pid,
        uid: info.pbi_uid,
        parent: info.pbi_ppid,
        started: (info.pbi_start_tvsec, info.pbi_start_tvusec),
    })
}

/// The process behind `command`, if it is the user's own `kubectl`, reads the same kubeconfig
/// as this app and itself listens on every one of `ports` for `127.0.0.1`.
async fn owned(pid: i32, command: &str, ports: &[u16], me: &Me) -> Option<Process> {
    let found = process(pid)?;
    if found.uid != me.uid || executable_name(pid as u32).as_deref() != Some("kubectl") {
        return None;
    }
    let (argv, environment) = argv_and_environment(pid).await?;
    // `ps` listed it earlier: the pid must still be running that command line.
    if external::parse(&argv.join(" ")) != external::parse(command) {
        return None;
    }
    // Without `PATH` the environment was not seen (the kernel's own strings are listed with
    // or without it), so it says nothing about the kubeconfig.
    let seen = environment
        .iter()
        .any(|v| v.to_str().is_some_and(|v| v.starts_with("PATH=")));
    let named = environment
        .iter()
        .find_map(|v| v.to_str()?.strip_prefix("KUBECONFIG="));
    if !seen || kubeconfig(named.map(Into::into)) != me.kubeconfig {
        return None;
    }
    for port in ports {
        if !listens(pid, *port).await {
            return None;
        }
    }
    Some(found)
}

async fn argv_and_environment(pid: i32) -> Option<(Vec<String>, Vec<OsString>)> {
    let read = move || {
        let mut system = sysinfo::System::new().ok()?;
        let pid = sysinfo::Pid::from_u32(pid as u32);
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            sysinfo::ProcessRefreshKind::nothing()
                .with_cmd(sysinfo::UpdateKind::Always)
                .with_environ(sysinfo::UpdateKind::Always),
        );
        let process = system.process(pid)?;
        let argv = process.cmd().iter().map(|a| a.to_str().map(str::to_string));
        Some((argv.collect::<Option<_>>()?, process.environ().to_vec()))
    };
    tokio::task::spawn_blocking(read).await.ok()?
}

/// Whether this pid holds a listening IPv4 socket on `port` that `127.0.0.1` reaches.
async fn listens(pid: i32, port: u16) -> bool {
    let Ok(mut lsof) = external_command("lsof") else {
        return false;
    };
    lsof.args(["-nP", "-w", "-a", "-p", &pid.to_string()])
        .args([&format!("-i4TCP:{port}"), "-sTCP:LISTEN", "-Fn"]);
    let Some(output) = bounded(&mut lsof, LSOF_LIMIT).await else {
        return false;
    };
    let local = [format!("n127.0.0.1:{port}"), format!("n*:{port}")];
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| local.iter().any(|l| l == line))
}

/// (pid, port) of each untracked forward naming `context` that `owned` accepts.
pub(super) async fn verified(
    processes: &[(i32, String)],
    context: &str,
    tracked: &[u32],
    me: &Me,
) -> HashSet<(i32, u16)> {
    let mut held = HashSet::new();
    for (pid, command) in processes {
        let Some(forward) = external::parse(command) else {
            continue;
        };
        if tracked.contains(&(*pid as u32)) || forward.context.as_deref() != Some(context) {
            continue;
        }
        for (_, port) in forward.ports {
            if owned(*pid, command, &[port], me).await.is_some() {
                held.insert((*pid, port));
            }
        }
    }
    held
}

/// Whether a KubeMetal other than this one, still running, started it. A parent that cannot
/// be named counts as one: an app replaced by an update has no readable path.
fn of_another_app(found: &Process, me: &Me) -> bool {
    // What an app that ended left behind belongs to launchd, which has another name.
    found.parent != me.pid
        && executable_name(found.parent).is_none_or(|name| name == env!("CARGO_PKG_NAME"))
}

/// SIGTERM, if the pid is still the process that was checked: `kubectl` ends at once on it.
fn terminate(found: &Process) -> bool {
    process(found.pid).is_some_and(|now| now.started == found.started)
        && unsafe { libc::kill(found.pid, libc::SIGTERM) == 0 }
}

/// Ends those of `candidates` that pass the checks and returns how many were signaled.
pub(super) async fn end_owned(candidates: &[(i32, &str)], me: &Me) -> usize {
    let mut ended = 0;
    for (pid, command) in candidates {
        let Some(forward) = external::parse(command) else {
            continue;
        };
        let ports: Vec<u16> = forward.ports.iter().map(|(_, port)| *port).collect();
        if let Some(found) = owned(*pid, command, &ports, me).await {
            if !of_another_app(&found, me) && terminate(&found) {
                ended += 1;
            }
        }
    }
    ended
}

/// Runs `command` to its end, or kills it after `limit`.
async fn bounded(
    command: &mut tokio::process::Command,
    limit: Duration,
) -> Option<std::process::Output> {
    command.kill_on_drop(true);
    tokio::time::timeout(limit, command.output())
        .await
        .ok()?
        .ok()
}

#[cfg(test)]
mod tests;
