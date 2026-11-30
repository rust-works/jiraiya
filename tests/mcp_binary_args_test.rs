//! Command-line handling of the `jiraiya-mcp` binary (rust-works/jiraiya#157).
//!
//! `--help` and `--version` must print and exit without starting the stdio
//! server, and an unexpected argument must be a usage error. stdin is
//! `/dev/null` throughout: a binary that started serving instead would read
//! EOF and fail, so a regression fails these tests rather than hanging them.

#![cfg(feature = "mcp")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::{Command, Output, Stdio};

fn run_mcp(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jiraiya-mcp"))
        .args(args)
        // Keep the developer's real request log out of it (rust-works/jiraiya#225).
        .env("JIRAIYA_LOG_DISABLE", "1")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run jiraiya-mcp")
}

#[test]
fn version_prints_version_and_exits() {
    let output = run_mcp(&["--version"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "status {:?}", output.status);
    assert_eq!(
        stdout.trim_end(),
        format!("jiraiya-mcp {}", jiraiya::build_info::long_version())
    );
    assert!(output.stderr.is_empty(), "stderr: {:?}", output.stderr);
}

#[test]
fn help_describes_the_server_and_exits() {
    let output = run_mcp(&["--help"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "status {:?}", output.status);
    for needle in [
        "Usage: jiraiya-mcp",
        "JIRAIYA_PROFILE",
        "JIRAIYA_INSTANCE",
        "RUST_LOG",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in {stdout}");
    }
}

#[test]
fn unknown_argument_is_a_usage_error() {
    let output = run_mcp(&["--profile", "work"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("unexpected argument '--profile'"),
        "stderr: {stderr}"
    );
    assert!(output.stdout.is_empty());
}
