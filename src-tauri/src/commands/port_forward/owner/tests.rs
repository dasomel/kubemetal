//! Real processes, all started here: a compiled stand-in named `kubectl` (or `kubemetal`) that
//! listens where it is told. Only these are inspected or signaled.
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use super::*;
use crate::test_wait::{wait_for, ChildGuard, GroupKill};

const SOURCE: &str = r#"
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

// Whether a socket inherited across the exec below is on `port`.
static int inherited(int port) {
    for (int fd = 3; fd < 16; fd++) {
        struct sockaddr_storage a;
        socklen_t n = sizeof a;
        if (!getsockname(fd, (void *)&a, &n) && ntohs(((struct sockaddr_in *)&a)->sin_port) == port)
            return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "--parent")) {
        if (fork() == 0) { execv(argv[2], argv + 2); _exit(1); }
        wait(NULL);
        return 0;
    }
    const char *address = getenv("STAND_IN_ADDRESS");
    if (!address) address = "127.0.0.1";
    int listened = 0;
    for (int i = 1; i < argc; i++) {
        if (!strchr(argv[i], ':') || !strcmp(address, "none")) continue;
        int port = atoi(argv[i]), v6 = strchr(address, ':') != NULL, s;
        if (port && inherited(port)) { listened = port; continue; }
        struct sockaddr_in a = {0};
        struct sockaddr_in6 b = {0};
        a.sin_family = AF_INET; a.sin_port = htons(port);
        b.sin6_family = AF_INET6; b.sin6_port = htons(port);
        inet_pton(a.sin_family, address, &a.sin_addr);
        inet_pton(b.sin6_family, address, &b.sin6_addr);
        s = socket(v6 ? AF_INET6 : AF_INET, SOCK_STREAM, 0);
        int one = 1;
        if (v6) setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &one, sizeof one);
        if (bind(s, v6 ? (void *)&b : (void *)&a, v6 ? sizeof b : sizeof a) || listen(s, 4))
            return 1;
        listened = port;
        // Port 0: the kernel chose one while binding it, so no one else can take it first.
        // The command line has to name it, so this process runs again with it: same pid,
        // same socket, same environment.
        if (!port) {
            socklen_t n = v6 ? sizeof b : sizeof a;
            static char word[64];
            if (getsockname(s, v6 ? (void *)&b : (void *)&a, &n)) return 1;
            int chosen = ntohs(v6 ? b.sin6_port : a.sin_port);
            snprintf(word, sizeof word, "%d%s", chosen, strchr(argv[i], ':'));
            argv[i] = word;
            execv(argv[0], argv);
            return 1;
        }
    }
    printf("ready %d %d\n", getpid(), listened);
    fflush(stdout);
    for (;;) pause();
}
"#;

/// The compiled stand-ins of one test, removed with it.
struct Programs(PathBuf);

impl Programs {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("km387-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("stand_in.c");
        std::fs::write(&source, SOURCE).unwrap();
        let status = Command::new("/usr/bin/cc")
            .arg(&source)
            .arg("-o")
            .arg(dir.join("kubectl"))
            .status()
            .unwrap();
        assert!(status.success());
        for name in ["kubemetal", "other-tool"] {
            std::fs::copy(dir.join("kubectl"), dir.join(name)).unwrap();
        }
        Self(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }

    /// The command line of a forward run by the program `name`.
    fn command(&self, name: &str, port: u16) -> String {
        let program = self.path(name);
        format!("{program} --context c port-forward -n default svc/mlflow {port}:5000")
    }

    /// Starts `name` on a port of the kernel's choosing: the child, its pid, the port and the
    /// command line that now names it.
    fn listening(&self, name: &str, envs: &[(&str, &str)]) -> (ChildGuard, i32, u16, String) {
        let (child, pid, port) = self.start(&self.command(name, 0), envs);
        (child, pid, port, self.command(name, port))
    }

    fn start(&self, command: &str, envs: &[(&str, &str)]) -> (ChildGuard, i32, u16) {
        let mut words = command.split(' ');
        let mut child = Command::new(words.next().unwrap());
        child
            .args(words)
            .env_remove("KUBECONFIG")
            .envs(envs.iter().copied())
            .stdout(Stdio::piped());
        let mut child = ChildGuard(child.spawn().unwrap());
        let (pid, port) = ready(child.stdout.take().unwrap());
        (child, pid, port)
    }
}

impl Drop for Programs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// (pid, the port it listens on or 0)
fn ready(stdout: std::process::ChildStdout) -> (i32, u16) {
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let (pid, port) = line
        .trim()
        .strip_prefix("ready ")
        .and_then(|rest| rest.split_once(' '))
        .expect(&line);
    (pid.parse().unwrap(), port.parse().unwrap())
}

fn me() -> Me {
    Me {
        kubeconfig: kubeconfig(None),
        ..Me::this()
    }
}

/// A port number for a command line that no stand-in binds.
fn unbound_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn running(child: &mut ChildGuard) -> bool {
    child.try_wait().unwrap().is_none()
}

async fn accepted(pid: i32, command: &str, port: u16, me: &Me) -> bool {
    owned(pid, command, &[port], me).await.is_some()
}

#[tokio::test]
async fn the_users_kubectl_that_listens_is_believed_and_ended() {
    let programs = Programs::new("own");
    for address in ["127.0.0.1", "0.0.0.0"] {
        let (mut child, pid, port, command) =
            programs.listening("kubectl", &[("STAND_IN_ADDRESS", address)]);

        let processes = [(pid, command.clone())];
        let held = verified(&processes, "c", &[], &me()).await;
        assert_eq!(held, [(pid, port)].into(), "{address}");
        // Only untracked forwards naming the saved context are looked at.
        assert!(verified(&processes, "d", &[], &me()).await.is_empty());
        let tracked = [pid as u32];
        assert!(verified(&processes, "c", &tracked, &me()).await.is_empty());
        assert_eq!(end_owned(&[(pid, &command)], &me()).await, 1, "{address}");
        wait_for("the forward ends", || (!running(&mut child)).then_some(()));
    }
}

/// (what is wrong, the program, its environment)
type Case = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

/// Each case differs from the accepted one in one thing. None of them is signaled.
#[tokio::test]
async fn a_process_that_is_not_all_of_that_is_neither_believed_nor_ended() {
    let programs = Programs::new("not");
    let cases: [Case; 5] = [
        ("another program", "other-tool", &[]),
        ("not listening", "kubectl", &[("STAND_IN_ADDRESS", "none")]),
        ("IPv6 only", "kubectl", &[("STAND_IN_ADDRESS", "::1")]),
        ("IPv6 wildcard", "kubectl", &[("STAND_IN_ADDRESS", "::")]),
        (
            "another kubeconfig",
            "kubectl",
            &[("KUBECONFIG", "/nonexistent")],
        ),
    ];
    for (case, program, envs) in cases {
        let (mut child, pid, port, command) = if case == "not listening" {
            let port = unbound_port();
            let command = programs.command(program, port);
            let (child, pid, _) = programs.start(&command, envs);
            (child, pid, port, command)
        } else {
            programs.listening(program, envs)
        };
        assert!(!accepted(pid, &command, port, &me()).await, "{case}");
        assert_eq!(end_owned(&[(pid, &command)], &me()).await, 0, "{case}");
        assert!(running(&mut child), "{case}");
    }

    let (mut child, pid, port, command) = programs.listening("kubectl", &[]);
    let another_user = Me {
        uid: me().uid + 1,
        ..me()
    };
    assert!(!accepted(pid, &command, port, &another_user).await);
    // The listing was of another process that had this pid.
    let stale = command.replace("--context c", "--context d");
    assert!(!accepted(pid, &stale, port, &me()).await);
    // It listens on one of the two ports it names.
    assert!(owned(pid, &command, &[port, unbound_port()], &me())
        .await
        .is_none());
    assert!(running(&mut child));

    // An environment that shows nothing does not show the kubeconfig either.
    let command = programs.command("kubectl", 0);
    let mut words = command.split(' ');
    let mut bare = Command::new(words.next().unwrap());
    bare.args(words).env_clear().stdout(Stdio::piped());
    let mut bare = ChildGuard(bare.spawn().unwrap());
    let (pid, port) = ready(bare.stdout.take().unwrap());
    let command = programs.command("kubectl", port);
    assert!(!accepted(pid, &command, port, &me()).await);
}

#[test]
fn an_unset_kubeconfig_is_the_one_in_the_home_directory() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".kube/config");
    for value in [None, Some("".into()), Some(home.clone().into_os_string())] {
        assert_eq!(kubeconfig(value), home);
    }
    assert_eq!(kubeconfig(Some("/k".into())), PathBuf::from("/k"));
}

#[test]
fn a_parent_that_cannot_be_named_is_taken_for_another_app() {
    let mut found = process(std::process::id() as i32).unwrap();
    // No process has this pid.
    found.parent = i32::MAX as u32;
    assert!(of_another_app(&found, &me()));
    found.parent = 1;
    assert!(!of_another_app(&found, &me()));
}

/// The pid listens elsewhere, and the port is held by another process.
#[tokio::test]
async fn the_port_must_be_held_by_that_very_process() {
    let programs = Programs::new("pid");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let other = listener.local_addr().unwrap().port();
    let command = programs.command("kubectl", other);
    let (_quiet, pid, _) = programs.start(&command, &[("STAND_IN_ADDRESS", "none")]);
    let _elsewhere = programs.listening("kubectl", &[]);

    assert!(!accepted(pid, &command, other, &me()).await);
}

#[test]
fn a_pid_that_is_no_longer_the_checked_process_is_not_signaled() {
    let programs = Programs::new("start");
    let (mut child, pid, ..) = programs.listening("kubectl", &[]);
    let mut earlier = process(pid).unwrap();
    earlier.started.1 ^= 1;

    assert!(!terminate(&earlier));
    assert!(running(&mut child));
}

#[tokio::test]
async fn a_forward_of_another_running_kubemetal_is_left_alone() {
    use std::os::unix::process::CommandExt;
    let programs = Programs::new("app");
    let command = programs.command("kubectl", 0);
    let mut app = Command::new(programs.path("kubemetal"));
    app.arg("--parent")
        .args(command.split(' '))
        .env_remove("KUBECONFIG")
        .stdout(Stdio::piped())
        .process_group(0);
    let mut app = ChildGuard(app.spawn().unwrap());
    let _group = GroupKill(app.id());
    let (pid, port) = ready(app.stdout.take().unwrap());
    let command = programs.command("kubectl", port);

    assert!(accepted(pid, &command, port, &me()).await);
    assert_eq!(end_owned(&[(pid, &command)], &me()).await, 0);
    assert!(process(pid).is_some());

    // The same forward is this app's to end when that KubeMetal is this one.
    let this = Me {
        pid: app.id(),
        ..me()
    };
    assert_eq!(end_owned(&[(pid, &command)], &this).await, 1);
}

#[tokio::test]
async fn a_command_that_does_not_end_is_given_up_and_killed() {
    let mut command = tokio::process::Command::new("/bin/sleep");
    command.arg("300");
    let output = tokio::time::timeout(
        crate::test_wait::HANG_LIMIT,
        bounded(&mut command, Duration::from_millis(50)),
    )
    .await
    .expect("never given up");
    assert!(output.is_none());

    // Giving up drops the run, which has to end the process.
    let programs = Programs::new("limit");
    let file = programs.0.join("pid");
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "echo $$ > \"$0\"; exec sleep 300"])
        .arg(&file);
    let pid = tokio::select! {
        _ = bounded(&mut command, crate::test_wait::HANG_LIMIT) => panic!("it ended"),
        pid = crate::test_wait::eventually("the command starts", || {
            std::fs::read_to_string(&file).ok()?.trim().parse::<u32>().ok()
        }) => pid,
    };
    crate::test_wait::eventually("the command is killed", || {
        (!crate::services::process::pid_is_alive(pid)).then_some(())
    })
    .await;
}
