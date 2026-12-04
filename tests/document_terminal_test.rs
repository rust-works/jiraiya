//! What the binary prints of text from the site: byte for byte into a pipe, and
//! without what a terminal acts on to a terminal. That covers a document (JFM,
//! ADF; rust-works/jiraiya#586) and serialized output (JSON, YAML;
//! rust-works/jiraiya#618).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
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
    let mut command = common::binary(env!("CARGO_BIN_EXE_jiraiya"));
    command.args(args).env("HOME", home).stdin(Stdio::null());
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
    shown_on_a_terminal(home, jiraiya(home, args))
}

/// [`on_a_terminal`] of `command`, whose standard error is kept in `home`.
fn shown_on_a_terminal(home: &Path, mut command: Command) -> (String, String) {
    // Written to the terminal after the command ends, to mark the end of what
    // the command wrote.
    const END: &[u8] = b"@end@";

    let pty = openpty(None, None).unwrap();
    let mut held = std::fs::File::from(pty.slave);
    let stderr_path = home.join("stderr");
    let mut child = command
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

/// A name that tries to reorder what is shown and to start a control sequence.
const HOSTILE_NAME: &str = "a\u{7f}\u{9b}2J\u{202e}b";

/// Serialized output of a listing, from a site whose names hold what a
/// terminal acts on.
#[tokio::test(flavor = "multi_thread")]
async fn serialized_output_is_the_same_data_on_a_terminal_and_in_a_pipe() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/resolution/search"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"isLast": true, "values": [
                {"id": "1", "name": HOSTILE_NAME}
            ]})),
        )
        .mount(&server)
        .await;

    let home = tempfile::TempDir::new().unwrap();
    for format in ["json", "jsonl", "yaml", "yamls"] {
        let args = ["jira", "resolution", "list", "-o", format];
        let command = || {
            let mut command = jiraiya(home.path(), &args);
            command
                .env("ATLASSIAN_EMAIL", "user@test.com")
                .env("ATLASSIAN_API_TOKEN", "token")
                .env("ATLASSIAN_INSTANCE_URL", server.uri());
            command
        };
        let (shown, _) = shown_on_a_terminal(home.path(), command());
        assert!(
            !shown.chars().any(acts_on_a_terminal),
            "{format}: {shown:?}"
        );

        let output = command().output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.contains('\u{202e}'), "{format}: {output:?}");
        // YAML's reader refuses the control characters JSON may hold.
        let read = |text: &str| -> Value {
            if format.starts_with("json") {
                serde_json::from_str(text).unwrap()
            } else {
                serde_norway::from_str(text).unwrap()
            }
        };
        assert_eq!(read(&shown), read(&output), "{format}");
    }
}

/// `log --follow` prints what is appended, and ends quietly when its reader
/// goes away.
#[test]
fn a_followed_log_is_unchanged_in_a_pipe_until_the_pipe_closes() {
    let home = tempfile::TempDir::new().unwrap();
    let log = home.path().join("log.jsonl");
    let line = format!(
        "{}\n",
        json!({"id": "1", "kind": "http", "url": HOSTILE_NAME})
    );
    std::fs::write(&log, &line).unwrap();
    let mut child = jiraiya(home.path(), &["log", "--follow", "--output", "json"])
        .env("JIRAIYA_LOG_FILE", &log)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    // Read on a thread, so that a line that never comes fails the test. It
    // closes the pipe once it has both lines.
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut first = String::new();
        output.read_line(&mut first).unwrap();
        sender.send(first).unwrap();
        let mut second = String::new();
        output.read_line(&mut second).unwrap();
        drop(output);
        sender.send(second).unwrap();
    });
    let mut next = || {
        receiver
            .recv_timeout(common::deadline())
            .unwrap_or_else(|e| {
                let _ = child.kill();
                panic!("no line from the followed log: {e}");
            })
    };
    // The line already there, then one appended while the log is followed.
    let mut append = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
    assert_eq!(next(), line);
    append.write_all(line.as_bytes()).unwrap();
    assert_eq!(next(), line);

    // A later line has nowhere to go. More than one is appended, as the first
    // may be read with the lines already there, whose broken pipe is passed
    // over, before the log is followed.
    let start = Instant::now();
    let status = loop {
        append.write_all(line.as_bytes()).unwrap();
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= common::deadline() {
            let _ = child.kill();
            panic!("the command did not exit");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success(), "{status:?}");
}

/// A record of the request log holds what the site sent, such as a name in a
/// URL.
#[test]
fn the_log_is_the_same_json_on_a_terminal_and_in_a_pipe() {
    let home = tempfile::TempDir::new().unwrap();
    let log = home.path().join("log.jsonl");
    let line = format!(
        "{}\n",
        json!({"id": "1", "kind": "http", "url": format!("/x/{HOSTILE_NAME}")})
    );
    std::fs::write(&log, &line).unwrap();
    for format in ["json", "full"] {
        let args = ["log", "--output", format];
        let command = || {
            let mut command = jiraiya(home.path(), &args);
            command.env("JIRAIYA_LOG_FILE", &log);
            command
        };
        let (shown, _) = shown_on_a_terminal(home.path(), command());
        assert!(
            !shown.chars().any(acts_on_a_terminal),
            "{format}: {shown:?}"
        );
        let shown: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(shown["url"], format!("/x/{HOSTILE_NAME}"), "{format}");

        let output = command().output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.contains('\u{202e}'), "{format}: {output:?}");
        if format == "json" {
            assert_eq!(output, line);
        }
    }
}
