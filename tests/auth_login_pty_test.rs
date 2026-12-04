//! `jiraiya auth login` under a pseudo-terminal: Ctrl-C at the token prompt
//! puts the terminal back before the command ends.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::io::{self, Read, Seek, Write};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::pty::openpty;
use nix::sys::signal::{kill, Signal};
use nix::sys::termios::{tcgetattr, LocalFlags};
use nix::unistd::Pid;

/// How long a diagnostic tool may run before a failure message goes without it.
const TOOL_LIMIT: Duration = Duration::from_secs(30);

fn try_echoes(fd: &OwnedFd) -> nix::Result<bool> {
    Ok(tcgetattr(fd)?.local_flags.contains(LocalFlags::ECHO))
}

fn echoes(fd: &OwnedFd) -> bool {
    try_echoes(fd).unwrap()
}

/// Kills the command if the test fails before it exits.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Polls `condition` until it holds, failing at [`common::deadline`] with
/// `what` and what `report` then says. `report` runs before the failure drops
/// anything the test holds.
fn wait_for(what: &str, mut condition: impl FnMut() -> bool, report: impl FnOnce() -> String) {
    let deadline = common::deadline();
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < deadline,
            "timed out waiting for {what}\n{}",
            report()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the terminal and the command look like when a wait on them times out
/// (rust-works/jiraiya#623). At the wait for the exit, echo on means the
/// terminal was put back and the command then did not end; echo off means it
/// was never put back.
///
/// Nothing here panics, and each tool is given up on after [`TOOL_LIMIT`], so
/// the timeout is still what fails the test.
fn stall_report(terminal: &OwnedFd, pid: Pid) -> String {
    // Read first: sampling suspends the command.
    let echo = match try_echoes(terminal) {
        Ok(true) => "on".to_owned(),
        Ok(false) => "off".to_owned(),
        Err(error) => format!("unknown ({error})"),
    };
    #[allow(unused_mut)] // only macOS adds to it
    let mut report = format!("terminal echo: {echo}\n{}", process_state(pid));
    #[cfg(target_os = "macos")]
    report.push_str(&thread_sample(pid));
    report
}

/// The command as `ps` shows it: on Linux, a line for each thread.
fn process_state(pid: Pid) -> String {
    let columns: &[&str] = if cfg!(target_os = "linux") {
        &["-L", "-o", "pid,tid,stat,wchan:32,time,etime,comm"]
    } else {
        &["-o", "pid,ppid,stat,wchan,time,etime,command"]
    };
    output_within(
        TOOL_LIMIT,
        Command::new("ps")
            .args(columns)
            .args(["-p", &pid.to_string()]),
    )
}

/// The command's threads over one second, from `sample`: the innermost frames
/// of each here, and the whole report left in the file the output names.
#[cfg(target_os = "macos")]
fn thread_sample(pid: Pid) -> String {
    // Without `-file`, `sample` writes its copy to /tmp.
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("auth-login-stall-{pid}.sample.txt"));
    // One left by an earlier command with the same id must not pass for this one.
    let _ = std::fs::remove_file(&path);
    let run = output_within(
        TOOL_LIMIT,
        Command::new("sample")
            .args([&pid.to_string(), "1", "-file"])
            .arg(&path),
    );
    let frames = std::fs::read(&path).map_or_else(
        |error| format!("no sample: {error}\n"),
        |report| innermost_frames(&String::from_utf8_lossy(&report)),
    );
    format!("{run}{frames}")
}

/// The call graph of a `sample` report, cut down for a failure message: for
/// each thread, the line that names it and the innermost [`FRAMES`] frames of
/// the call path it was most often in. Threads whose frames are the same, such
/// as idle workers, share one listing. A report without a call graph gives
/// nothing.
#[cfg(target_os = "macos")]
fn innermost_frames(report: &str) -> String {
    const FRAMES: usize = 10;
    // A Rust symbol can run to a thousand characters.
    const SYMBOL: usize = 160;
    // A thread's line starts with its sample count, a frame's with the tree
    // drawn to its left. The column a count starts in is its depth in the tree.
    let names_thread = |line: &str| {
        line.get(4..)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let column = |line: &str| line.find(|c: char| c.is_ascii_digit());
    let cut = |indent: &str, line: &str| -> String {
        let line = line.trim_start_matches([' ', '+', '!', ':', '|']);
        // What follows the symbol says where the frame is, so it is kept whole.
        let (symbol, place) = line.split_at(line.find("  (in ").unwrap_or(line.len()));
        let symbol: String = symbol.chars().take(SYMBOL).collect();
        format!("{indent}{symbol}{place}\n")
    };
    let graph = report
        .split_once("Call graph:\n")
        .map_or("", |(_, rest)| rest);
    let lines: Vec<&str> = graph.lines().take_while(|line| !line.is_empty()).collect();
    // Each listing of frames, after the lines naming the threads that have it.
    let mut stacks: Vec<(String, String)> = Vec::new();
    for thread in lines.chunk_by(|_, next| !names_thread(next)) {
        let (name, frames) = (cut("", thread[0]), &thread[1..]);
        // Where the tree branches, `sample` lists the most sampled branch
        // first: its path ends where the depth first stops growing.
        let branch = frames
            .windows(2)
            .position(|pair| column(pair[1]) <= column(pair[0]));
        let path = &frames[..branch.map_or(frames.len(), |end| end + 1)];
        let innermost: String = path[path.len().saturating_sub(FRAMES)..]
            .iter()
            .map(|line| cut("  ", line))
            .collect();
        match stacks.iter_mut().find(|(_, same)| *same == innermost) {
            Some((names, _)) => names.push_str(&name),
            None => stacks.push((name, innermost)),
        }
    }
    stacks
        .into_iter()
        .map(|(names, frames)| names + &frames)
        .collect()
}

/// `command`, how it ended and what it printed, for a failure message. A
/// command that cannot be run is reported rather than a panic, and one still
/// running after `limit` is killed, so it cannot hang the test.
fn output_within(limit: Duration, command: &mut Command) -> String {
    let result =
        run_within(limit, command).unwrap_or_else(|error| format!("could not run it: {error}\n"));
    format!("$ {command:?}\n{result}")
}

fn run_within(limit: Duration, command: &mut Command) -> io::Result<String> {
    // A file rather than a pipe, which a command could fill and then stall on.
    let mut output = tempfile::tempfile()?;
    let mut tool = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .spawn()?;
    let start = Instant::now();
    let ended = loop {
        if let Some(status) = tool.try_wait()? {
            break status.to_string();
        }
        if start.elapsed() >= limit {
            // Not waited for: a command the kill cannot end would hang the wait.
            let _ = tool.kill();
            break format!("killed after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    output.rewind()?;
    let mut printed = Vec::new();
    output.read_to_end(&mut printed)?;
    Ok(format!("{ended}\n{}", String::from_utf8_lossy(&printed)))
}

/// `jiraiya auth login` with `HOME` at `home` and no credential variables.
fn login_command(home: &std::path::Path) -> Command {
    let mut command = common::binary(env!("CARGO_BIN_EXE_jiraiya"));
    command
        .args(["auth", "login"])
        .env("HOME", home)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[test]
fn piped_input_is_read_without_hiding() {
    let home = tempfile::TempDir::new().unwrap();
    let mut child = Reaped(
        login_command(home.path())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    child
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(b"https://example.atlassian.net\nuser@example.com\ndummy-token\n")
        .unwrap();

    let mut status = None;
    wait_for(
        "the command to exit",
        || {
            status = child.0.try_wait().unwrap();
            status.is_some()
        },
        String::new,
    );
    assert!(status.unwrap().success());
    let settings = std::fs::read_to_string(home.path().join(".jiraiya/settings.json")).unwrap();
    assert!(settings.contains("dummy-token"));
}

#[test]
fn ctrl_c_at_the_token_prompt_restores_echo_and_exits_130() {
    let home = tempfile::TempDir::new().unwrap();
    let pty = openpty(None, None).unwrap();
    let observer = pty.slave.try_clone().unwrap();

    let mut child = Reaped(
        login_command(home.path())
            .stdin(Stdio::from(pty.slave))
            .spawn()
            .unwrap(),
    );

    let mut master = std::fs::File::from(pty.master);
    master
        .write_all(b"https://example.atlassian.net\nuser@example.com\n")
        .unwrap();

    let pid = Pid::from_raw(i32::try_from(child.0.id()).unwrap());
    let report = || stall_report(&observer, pid);

    // Echo goes off when the token prompt opens.
    wait_for("the token prompt", || !echoes(&observer), report);
    kill(pid, Signal::SIGINT).unwrap();

    let mut status = None;
    wait_for(
        "the command to exit",
        || {
            status = child.0.try_wait().unwrap();
            status.is_some()
        },
        report,
    );
    assert_eq!(status.unwrap().code(), Some(130));
    assert!(echoes(&observer), "the terminal was left with echo off");
    assert!(!home.path().join(".jiraiya/settings.json").exists());
}
