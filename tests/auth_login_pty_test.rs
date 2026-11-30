//! `jiraiya auth login` under a pseudo-terminal: Ctrl-C at the token prompt
//! puts the terminal back before the command ends.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::pty::openpty;
use nix::sys::signal::{kill, Signal};
use nix::sys::termios::{tcgetattr, LocalFlags};
use nix::unistd::Pid;

/// How long the command may take to reach the token prompt, and to exit.
const DEADLINE: Duration = Duration::from_secs(30);

fn echoes(fd: &OwnedFd) -> bool {
    tcgetattr(fd)
        .unwrap()
        .local_flags
        .contains(LocalFlags::ECHO)
}

/// Kills the command if the test fails before it exits.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Polls `condition` until it holds, failing with `what` at the deadline.
fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn ctrl_c_at_the_token_prompt_restores_echo_and_exits_130() {
    let home = tempfile::TempDir::new().unwrap();
    let pty = openpty(None, None).unwrap();
    let observer = pty.slave.try_clone().unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_jiraiya"));
    command
        .args(["auth", "login"])
        .env("HOME", home.path())
        .stdin(Stdio::from(pty.slave))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("ATLASSIAN_") || name.starts_with("JIRAIYA_") {
            command.env_remove(&key);
        }
    }
    let mut child = Reaped(command.spawn().unwrap());

    let mut master = std::fs::File::from(pty.master);
    master
        .write_all(b"https://example.atlassian.net\nuser@example.com\n")
        .unwrap();

    // Echo goes off when the token prompt opens.
    wait_for("the token prompt", || !echoes(&observer));
    let pid = Pid::from_raw(i32::try_from(child.0.id()).unwrap());
    kill(pid, Signal::SIGINT).unwrap();

    let mut status = None;
    wait_for("the command to exit", || {
        status = child.0.try_wait().unwrap();
        status.is_some()
    });
    assert_eq!(status.unwrap().code(), Some(130));
    assert!(echoes(&observer), "the terminal was left with echo off");
    assert!(!home.path().join(".jiraiya/settings.json").exists());
}
