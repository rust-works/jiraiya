//! A source guard over `tests/`: no test reaches the developer's own
//! `~/.jiraiya/settings.json` (rust-works/jiraiya#604).
//!
//! The binaries and the integration-test crates link the library without
//! `cfg(test)`, so only what a test sets up keeps them away from that file.
//! `tests/common` sets it up; this guard fails a test that goes around it.
//! Library unit tests need none of this: their builds look for settings only
//! in a home a test could have made, and `test_support` keeps the developer's
//! variables from them (rust-works/jiraiya#879).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

/// The helpers, which do the sandboxing, and this file, which quotes what it
/// looks for.
const EXEMPT: [&str; 2] = ["common/mod.rs", "hermetic_test.rs"];

/// Loads the developer's credentials on purpose, and is ignored unless asked
/// for.
const LIVE_PROBE: &str = "live_link_probe.rs";

/// The calls that may come before `env!("CARGO_BIN_EXE_...")`.
const HELPERS: [&str; 2] = ["common::binary(env!(\"", "common::logged_binary(env!(\""];

/// What a test may not contain, written without spaces, and why.
const FORBIDDEN: [(&str, &str); 11] = [
    (
        "env_clear(",
        "removes the sandboxed HOME, so a binary finds the developer's; `common::binary` \
         already removes their variables",
    ),
    (
        "env_remove(\"HOME\")",
        "removes the sandboxed HOME, so a binary finds the developer's",
    ),
    (
        "remove_var(\"HOME\")",
        "removes the sandboxed HOME, so the developer's is found",
    ),
    (
        "JiraiyaServer::",
        "builds a server that reads the developer's settings; use `common::server` or \
         `common::server_with`",
    ),
    (
        "JiraiyaServeras",
        "renames the server, hiding how it is built from this guard",
    ),
    (
        "build_server(",
        "builds a server that reads the developer's settings; use `common::server_with`",
    ),
    (
        "Cli::",
        "runs a command in process, on the developer's settings; spawn it with `common::binary`",
    ),
    (
        "cli::Cli",
        "imports the command line to run in process, on the developer's settings; spawn it \
         with `common::binary`",
    ),
    ("create_client", "loads the developer's credentials"),
    ("load_credentials", "loads the developer's credentials"),
    ("Settings::load", "loads the developer's settings"),
];

/// Why `source`, the text of the test file `name`, may reach the developer's
/// settings; nothing when it cannot.
fn violations(name: &str, source: &str) -> Vec<String> {
    // Comments may name anything, and rustfmt may break a call anywhere.
    let code: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut found = Vec::new();
    for (at, _) in code.match_indices("CARGO_BIN_EXE_") {
        if !HELPERS.iter().any(|helper| code[..at].ends_with(helper)) {
            found.push(format!(
                "{name}: runs a binary other than through `common::binary(env!(\"CARGO_BIN_EXE_...\"))` \
                 or `common::logged_binary`"
            ));
        }
    }
    for (pattern, why) in FORBIDDEN {
        // `Settings::load` also covers `SettingsEnv::load`.
        let present = code.contains(pattern)
            || (pattern == "Settings::load" && code.contains("SettingsEnv::load"));
        let allowed = name == LIVE_PROBE && pattern == "load_credentials";
        if present && !allowed {
            found.push(format!("{name}: `{pattern}` {why}"));
        }
    }
    found
}

/// Every `.rs` file under `dir`.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    files
}

#[test]
fn tests_reach_binaries_and_servers_only_through_the_helpers() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut checked = Vec::new();
    let mut found = Vec::new();
    for path in rust_files(&tests) {
        let name = path
            .strip_prefix(&tests)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT.contains(&name.as_str()) {
            continue;
        }
        found.extend(violations(&name, &fs::read_to_string(&path).unwrap()));
        checked.push(name);
    }
    // The walk found the files it is here for.
    for name in ["integration_test.rs", "mcp_integration_test.rs", LIVE_PROBE] {
        assert!(checked.iter().any(|file| file == name), "{checked:?}");
    }
    assert!(
        found.is_empty(),
        "tests that may read the developer's ~/.jiraiya/settings.json \
         (rust-works/jiraiya#604):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_guard_catches_each_way_around_the_helpers() {
    for source in [
        r#"Command::new(env!("CARGO_BIN_EXE_jiraiya"))"#,
        "let bin = env!(\"CARGO_BIN_EXE_jiraiya-mcp\");",
        r"common::binary(exe).env_clear()",
        r#"command.env_remove("HOME")"#,
        r#"std::env::remove_var("HOME")"#,
        "let server = JiraiyaServer::new();",
        "JiraiyaServer::with_tool_selection(&selection)",
        "jiraiya::mcp::build_server(&env, &settings)",
        "jiraiya::Cli::parse_from(args)",
        "use jiraiya::cli::Cli;",
        "use jiraiya::mcp::JiraiyaServer as Server;",
        "let (client, _) = create_client()?;",
        "let credentials = load_credentials();",
        "let settings = Settings::load();",
        "let env = SettingsEnv::load();",
    ] {
        assert_eq!(violations("new_test.rs", source).len(), 1, "{source}");
    }
}

#[test]
fn the_guard_allows_the_helpers_comments_and_the_live_probe() {
    for source in [
        r#"common::binary(env!("CARGO_BIN_EXE_jiraiya")).arg("--help")"#,
        "common::logged_binary(\n    env!(\"CARGO_BIN_EXE_jiraiya\"),\n    &log,\n)",
        "    // Never Command::new(env!(\"CARGO_BIN_EXE_jiraiya\")).",
        "/// As `JiraiyaServer::new` builds it.",
        "let server = common::server();",
    ] {
        assert_eq!(violations("new_test.rs", source), [""; 0], "{source}");
    }
    assert_eq!(violations(LIVE_PROBE, "load_credentials()"), [""; 0]);
    assert_eq!(violations(LIVE_PROBE, "Settings::load()").len(), 1);
}
