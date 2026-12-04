//! Helpers shared by the integration tests. Each `tests/*.rs` file is its own
//! crate, so a file that needs them declares `mod common;`. Their own tests are
//! in `tests/common_test.rs`, so that they run once.
//!
//! These crates, and the binaries they run, link the library as it ships,
//! without `cfg(test)`, so nothing in it keeps them away from the developer's
//! own `~/.jiraiya/settings.json` (rust-works/jiraiya#604). A test therefore
//! runs a binary only through [`binary`] or [`logged_binary`], and builds an
//! MCP server only through `server` or `server_with`, which
//! `tests/hermetic_test.rs` checks.

// A crate that declares `mod common;` need not use every helper.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

/// A home directory that holds nothing, so that no settings are found in it.
/// Nothing creates it: a test that writes under `HOME` sets one of its own. It
/// is under the build directory, where nobody else can put settings in it, as
/// they could in a shared temporary directory.
pub fn no_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("no-home-{}", std::process::id()))
}

/// Variables that choose credentials, a site or tools. They are removed
/// whether or not they are set now, since a test running alongside may set one
/// before a command is spawned.
pub const DEVELOPER_VARS: [&str; 12] = [
    "ATLASSIAN_API_TOKEN",
    "ATLASSIAN_EMAIL",
    "ATLASSIAN_INSTANCE_URL",
    "ATLASSIAN_PAT",
    "JIRAIYA_ALLOW_INSECURE_HTTP",
    "JIRAIYA_INSTANCE",
    "JIRAIYA_LOG_FILE",
    "JIRAIYA_MCP_DISABLED_TOOLS",
    "JIRAIYA_MCP_ENABLED_TOOLS",
    "JIRAIYA_MCP_READ_ONLY",
    "JIRAIYA_MCP_TOOLSETS",
    "JIRAIYA_PROFILE",
];

/// [`DEVELOPER_VARS`], and every other `ATLASSIAN_*` or `JIRAIYA_*` variable
/// set now, except [`TIMEOUT_SCALE_VAR`], which is for the tests themselves.
fn developer_vars() -> Vec<OsString> {
    let set = std::env::vars_os().map(|(name, _)| name).filter(|name| {
        let name = name.to_string_lossy();
        (name.starts_with("ATLASSIAN_") || name.starts_with("JIRAIYA_"))
            && name != TIMEOUT_SCALE_VAR
    });
    DEVELOPER_VARS
        .iter()
        .map(OsString::from)
        .chain(set)
        .collect()
}

/// A command for `exe`, one of this crate's binaries
/// (`env!("CARGO_BIN_EXE_...")`), that cannot reach the developer's settings:
/// `HOME` is [`no_home`], the developer's `ATLASSIAN_*`, `JIRAIYA_*` and
/// `RUST_LOG` variables are removed, and the request log is off, so nothing is
/// appended to the developer's own (rust-works/jiraiya#225). What the test then
/// sets on the command wins.
pub fn binary(exe: &str) -> Command {
    refuse_settings_that_cannot_be_hidden();
    let mut command = Command::new(exe);
    for name in developer_vars() {
        command.env_remove(name);
    }
    command
        .env_remove("RUST_LOG")
        .env("HOME", no_home())
        .env("JIRAIYA_LOG_DISABLE", "1");
    command
}

/// [`binary`], with the request log on and written to `log`.
pub fn logged_binary(exe: &str, log: &Path) -> Command {
    let mut command = binary(exe);
    command
        .env_remove("JIRAIYA_LOG_DISABLE")
        .env("JIRAIYA_LOG_FILE", log);
    command
}

/// Does to this test process, once, what [`binary`] does to a command, for a
/// test that runs the library in process. Call it before saving a variable to
/// restore later, so that what is restored is not the developer's own.
pub fn sandbox_env() {
    static SANDBOX: Once = Once::new();
    refuse_settings_that_cannot_be_hidden();
    SANDBOX.call_once(|| {
        for name in developer_vars() {
            std::env::remove_var(name);
        }
        std::env::set_var("HOME", no_home());
        std::env::set_var("JIRAIYA_LOG_DISABLE", "1");
    });
}

/// A server to run in this process, after [`sandbox_env`].
#[cfg(feature = "mcp")]
pub fn server() -> jiraiya::mcp::JiraiyaServer {
    sandbox_env();
    jiraiya::mcp::JiraiyaServer::new()
}

/// [`server`] with `selection` of the tools (rust-works/jiraiya#441).
#[cfg(feature = "mcp")]
pub fn server_with(
    selection: &jiraiya::mcp::toolsets::ToolSelection,
) -> anyhow::Result<jiraiya::mcp::JiraiyaServer> {
    sandbox_env();
    jiraiya::mcp::JiraiyaServer::with_tool_selection(selection)
}

/// A Windows release build finds the home directory without reading `HOME`
/// (`utils::path::home_dir`), so there the developer's own settings cannot be
/// hidden: fails the test if there are any, rather than let it load them and
/// perhaps send requests to a real site (rust-works/jiraiya#331). Elsewhere,
/// and in a debug build, there is nothing to do.
fn refuse_settings_that_cannot_be_hidden() {
    #[cfg(all(windows, not(debug_assertions)))]
    if let Some(home) = dirs::home_dir() {
        let settings = home.join(".jiraiya").join("settings.json");
        assert!(
            !settings.exists(),
            "{} exists, and a release test build cannot hide it on Windows; run the tests \
             without --release, or move it aside",
            settings.display()
        );
    }
}

/// Multiplies [`deadline`], for a machine slow enough that even the default
/// is too short: `JIRAIYA_TEST_TIMEOUT_SCALE=4 cargo test`.
pub const TIMEOUT_SCALE_VAR: &str = "JIRAIYA_TEST_TIMEOUT_SCALE";

/// [`deadline`] before scaling.
const BASE_DEADLINE: Duration = Duration::from_secs(60);

/// How long a test waits on a spawned binary or a server before calling it
/// hung: 60 s, times `JIRAIYA_TEST_TIMEOUT_SCALE` when that is set.
///
/// The limit only ends a test that would otherwise hang, so it is generous. A
/// passing test never waits for it, but the first run of a freshly linked
/// binary on a loaded machine can take several seconds (rust-works/jiraiya#214).
pub fn deadline() -> Duration {
    scaled(
        BASE_DEADLINE,
        std::env::var(TIMEOUT_SCALE_VAR).ok().as_deref(),
    )
}

/// `base` times the scale in `raw`, or `base` itself when `raw` is `None`. A
/// product too large for a [`Duration`] saturates, which tokio's `timeout`
/// treats as no deadline.
///
/// # Panics
///
/// If `raw` is not a finite positive number, so a mistyped scale fails loudly
/// instead of being ignored.
pub fn scaled(base: Duration, raw: Option<&str>) -> Duration {
    let Some(raw) = raw else {
        return base;
    };
    let scale = raw
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|scale| scale.is_finite() && *scale > 0.0);
    let Some(scale) = scale else {
        panic!("{TIMEOUT_SCALE_VAR} must be a positive number, got {raw:?}");
    };
    Duration::try_from_secs_f64(base.as_secs_f64() * scale).unwrap_or(Duration::MAX)
}
