//! A document (JFM, ADF) printed by the binary: byte for byte into a pipe, and
//! without what a terminal acts on to a terminal (rust-works/jiraiya#586).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::pty::openpty;
use serde_json::{json, Value};

/// A document whose text tries to clear the screen, retitle the window and
/// reorder what is shown.
fn hostile() -> Value {
    json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [
            {"type": "text", "text": "a\u{1b}[2J\u{1b}]0;title\u{7}\u{7f}\u{9b}\u{202e}b"}
        ]}
    ]})
}

/// Whether a terminal acts on `c`, other than by breaking a line.
fn acts_on_a_terminal(c: char) -> bool {
    (c.is_control() && c != '\n') || c == '\u{202e}'
}

/// `jiraiya` with `args`, `HOME` at `home` and no credential variables.
fn jiraiya(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jiraiya"));
    command
        .args(args)
        .env("HOME", home)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("ATLASSIAN_") || name.starts_with("JIRAIYA_") {
            command.env_remove(&key);
        }
    }
    command
}

/// The standard output of a successful run into a pipe.
fn piped(home: &Path, args: &[&str]) -> String {
    let output = jiraiya(home, args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// The standard output and standard error of a successful run whose standard
/// output is a terminal.
fn on_a_terminal(home: &Path, args: &[&str]) -> (String, String) {
    // Written to the terminal after the command ends, to mark the end of what
    // the command wrote.
    const END: &[u8] = b"@end@";

    let pty = openpty(None, None).unwrap();
    let mut held = std::fs::File::from(pty.slave);
    let stderr_path = home.join("stderr");
    let mut child = jiraiya(home, args)
        .stdout(Stdio::from(held.try_clone().unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();

    // Read as the command writes, so that it cannot fill the terminal's buffer.
    let mut master = std::fs::File::from(pty.master);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut shown = Vec::new();
        let mut buffer = [0; 1024];
        while !shown.ends_with(END) {
            let read = master.read(&mut buffer).unwrap();
            assert!(read > 0, "the terminal closed");
            shown.extend_from_slice(&buffer[..read]);
        }
        shown.truncate(shown.len() - END.len());
        sender.send(shown).unwrap();
    });

    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= common::deadline() {
            let _ = child.kill();
            panic!("the command did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    held.write_all(END).unwrap();
    let shown = receiver.recv_timeout(common::deadline()).unwrap();
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(status.success(), "{stderr}");
    // The terminal ends each line with a carriage return of its own.
    let shown = String::from_utf8(shown).unwrap().replace("\r\n", "\n");
    (shown, stderr)
}

#[test]
fn jfm_is_safe_on_a_terminal_and_unchanged_in_a_pipe() {
    let home = tempfile::TempDir::new().unwrap();
    let adf = home.path().join("in.json");
    std::fs::write(&adf, hostile().to_string()).unwrap();
    let args = ["convert", "from-adf", adf.to_str().unwrap()];

    let (shown, stderr) = on_a_terminal(home.path(), &args);
    assert!(!shown.chars().any(acts_on_a_terminal), "{shown:?}");
    assert_eq!(shown, "a[2J]0;titleb\n");
    assert!(
        stderr.contains("6 control or bidirectional character(s)"),
        "{stderr:?}"
    );

    let jfm = piped(home.path(), &args);
    assert_eq!(jfm, "a\u{1b}[2J\u{1b}]0;title\u{7}\u{7f}\u{9b}\u{202e}b\n");
    let saved = home.path().join("out.md");
    std::fs::write(&saved, jfm).unwrap();
    let back = piped(home.path(), &["convert", "to-adf", saved.to_str().unwrap()]);
    assert_eq!(serde_json::from_str::<Value>(&back).unwrap(), hostile());
}

#[test]
fn adf_is_the_same_json_on_a_terminal_and_in_a_pipe() {
    let home = tempfile::TempDir::new().unwrap();
    let jfm = home.path().join("in.md");
    std::fs::write(&jfm, "a\u{1b}\u{7f}\u{9b}\u{202e}b\n").unwrap();
    let args = ["convert", "to-adf", jfm.to_str().unwrap()];

    let (shown, stderr) = on_a_terminal(home.path(), &args);
    assert!(!shown.chars().any(acts_on_a_terminal), "{shown:?}");
    assert!(
        shown.contains("a\\u001b\\u007f\\u009b\\u202eb"),
        "{shown:?}"
    );
    assert_eq!(stderr, "");

    let output = piped(home.path(), &args);
    assert!(output.contains("\u{7f}\u{9b}\u{202e}"), "{output:?}");
    assert_eq!(
        serde_json::from_str::<Value>(&shown).unwrap(),
        serde_json::from_str::<Value>(&output).unwrap()
    );
}
