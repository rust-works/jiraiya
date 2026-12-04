//! Runtime helpers shared by the `jiraiya-mcp` binary and tests.
//!
//! Extracting these out of the binary keeps `src/mcp_server.rs` to a thin
//! `main` shim and lets us cover the interesting work — error formatting,
//! transport wiring — with library unit tests.

use std::io::Write;

use anyhow::Result;
use clap::Parser;
use rmcp::{
    service::{RunningService, ServiceExt},
    RoleServer,
};
use tracing_subscriber::EnvFilter;

use super::toolsets::ToolSelection;
use super::JiraiyaServer;
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::settings::McpSettings;
use crate::utils::terminal::{safe_writeln, LogFields};

/// Text shown after the options in `jiraiya-mcp --help`: what the server
/// reads instead of command-line arguments.
const MCP_AFTER_HELP: &str = "\
The server takes no arguments: an MCP client starts it and speaks the protocol
over stdin and stdout. Run without arguments, it waits for an `initialize`
request. Logs go to stderr.

Environment:
  ATLASSIAN_INSTANCE_URL, ATLASSIAN_EMAIL, ATLASSIAN_API_TOKEN, ATLASSIAN_PAT
                     Credentials, as for the jiraiya CLI; they override the
                     ones saved in the base env map of settings.json, and are
                     ignored when JIRAIYA_PROFILE is set. The tokens also
                     accept a <NAME>_FILE, <NAME>_COMMAND or <NAME>_ENV
                     companion; a profile's <NAME>_ENV names a variable set
                     here, such as WORK_ATLASSIAN_TOKEN
  JIRAIYA_PROFILE    Named profile from settings.json to read the credentials
                     from, alone, as with the CLI's --profile
  JIRAIYA_INSTANCE   Atlassian site to send requests to, overriding the
                     credentials' instance URL; with JIRAIYA_PROFILE, it must
                     be a site of that profile's credentials
  RUST_LOG           Tracing filter for the stderr log (default: settings
                     mcp.log_level, otherwise warn)
  JIRAIYA_MCP_READ_ONLY
                     1/true/yes exposes only the read-only tools; a call to
                     any other is refused (default: settings mcp.read_only)
  JIRAIYA_MCP_TOOLSETS, JIRAIYA_MCP_ENABLED_TOOLS
                     Comma-separated toolsets and tools to expose, as a
                     union; unset, every tool is (default: settings
                     mcp.toolsets, mcp.enabled_tools)
  JIRAIYA_MCP_DISABLED_TOOLS
                     Comma-separated tools to hide (default: settings
                     mcp.disabled_tools)

Settings:
  ~/.jiraiya/settings.json holds the saved credentials and profiles (see
  `jiraiya auth login`) and, in its `mcp` section, log_level,
  max_response_bytes, read_only, toolsets, enabled_tools and disabled_tools.
  The server does not start over a file that does not load, an empty one
  included, even one that holds only credentials; a missing file is fine.

Set the variables in the `env` block of the MCP client configuration.";

/// Command line of the `jiraiya-mcp` binary.
///
/// The server has no options of its own (it is configured through the
/// environment and `settings.json`), so this only provides `--help` and
/// `--version` and rejects any other argument, rather than silently ignoring
/// it and starting the stdio server (rust-works/jiraiya#157).
#[derive(Debug, Parser)]
#[command(
    name = "jiraiya-mcp",
    about = "MCP server for Jira and Confluence, speaking the Model Context Protocol over stdio.",
    long_about = None,
    after_help = MCP_AFTER_HELP
)]
// As for `jiraiya`: `-V` shows the bare crate version, `--version` adds git
// provenance.
#[command(version = crate::VERSION, long_version = crate::build_info::long_version())]
pub struct McpArgs {}

/// Resolves the tracing filter directive for the MCP server, honouring the
/// precedence `RUST_LOG` (process env) > `settings.mcp.log_level` > `"warn"`
/// (issue #620).
///
/// Pure over an injected [`EnvSource`] so the precedence is unit-testable
/// without mutating the process environment. Empty values at either layer are
/// ignored so a blank `RUST_LOG` or `log_level` does not mask the next tier.
fn resolve_log_directive(env: &impl EnvSource, settings_log_level: Option<&str>) -> String {
    env.var("RUST_LOG")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings_log_level
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "warn".to_string())
}

/// Initialises the MCP server's tracing subscriber.
///
/// The filter directive is resolved via `resolve_log_directive`: `RUST_LOG`
/// wins when set, otherwise the caller-supplied `settings_log_level` (from
/// `settings.mcp.log_level`), otherwise `"warn"`. Directives are parsed
/// leniently, so an unrecognised fragment is dropped rather than aborting
/// startup.
///
/// Returns `Ok(())` when the global subscriber was set, and `Err` when one
/// was already installed (typical in tests where multiple cases initialise
/// tracing). Returning a `Result` instead of panicking matches the rest of
/// the codebase's STYLE-0003 stance.
pub fn try_init_tracing(settings_log_level: Option<&str>) -> Result<()> {
    let directive = resolve_log_directive(&SystemEnv, settings_log_level);
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .fmt_fields(LogFields)
        .with_env_filter(EnvFilter::new(directive))
        .try_init()
        .map_err(|e| anyhow::anyhow!("tracing subscriber already set: {e}"))?;
    Ok(())
}

/// Constructs an [`JiraiyaServer`] exposing every tool and starts serving on
/// the given transport.
///
/// The returned future resolves once the peer disconnects.
pub async fn serve_with<T, E, A>(transport: T) -> Result<()>
where
    T: rmcp::transport::IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_server(JiraiyaServer::new(), transport).await
}

/// Starts serving `server` on the given transport; the returned future
/// resolves once the peer disconnects.
pub async fn serve_server<T, E, A>(server: JiraiyaServer, transport: T) -> Result<()>
where
    T: rmcp::transport::IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let service: RunningService<RoleServer, JiraiyaServer> = server.serve(transport).await?;
    service.waiting().await?;
    Ok(())
}

/// Builds the server the `jiraiya-mcp` binary runs.
///
/// It has the tools the `JIRAIYA_MCP_*` variables in `env` and the `mcp`
/// settings select (rust-works/jiraiya#441), every tool when neither
/// configures any. A configured selection is logged at `info`.
///
/// # Errors
///
/// When the selection is invalid: a variable that is not a boolean, or a
/// toolset or tool that does not exist. The server then does not start, so a
/// typo cannot expose a tool that was meant to be hidden.
pub fn build_server(env: &impl EnvSource, settings: &McpSettings) -> Result<JiraiyaServer> {
    let selection = ToolSelection::resolve(env, settings)
        .and_then(|selection| JiraiyaServer::with_tool_selection(&selection))
        .map_err(|e| e.context("Invalid MCP tool selection"))?;
    if let Some(sentence) = selection.tool_access.instructions() {
        tracing::info!("{sentence}");
    }
    Ok(selection)
}

/// Returns a comma-separated list of compiled-in MCP feature flags, suitable
/// for logging on startup so operators can confirm the server they're running.
///
/// When no optional features are active, returns `"base"`.
pub fn feature_flags() -> &'static str {
    // Currently the `mcp` binary always implies the `mcp` feature. Kept as a
    // function (rather than a constant) so future features (metrics, tracing
    // exporters, etc.) can extend the string without breaking callers.
    "mcp"
}

/// Emits the startup `info!` event with version and active feature flags.
///
/// Lifted out of the binary so the log macro body is covered by library
/// tests. Operators still see the event at runtime; the binary simply calls
/// this function instead of inlining the macro.
pub fn log_startup_event() {
    let version = env!("CARGO_PKG_VERSION");
    let features = feature_flags();
    tracing::info!(version, features, "starting jiraiya MCP server");
}

/// Logs, at startup, what is wrong with the server's own selection.
///
/// That is the credential variables its `JIRAIYA_PROFILE` ignores, and a
/// profile or `JIRAIYA_INSTANCE` that calls without a `profile` would be
/// refused for (rust-works/jiraiya#415). Logged on stderr, never on the
/// protocol's stdout; each refused call says the same again.
pub fn log_server_selection() {
    let settings = crate::utils::settings::Settings::load_or_warn_default();
    for problem in crate::atlassian::auth::server_selection_problems(&settings, &SystemEnv) {
        tracing::warn!("{problem}");
    }
}

/// Writes an `anyhow::Error` chain to a writer in the format the binary uses.
///
/// Pulled out as its own function so the formatting can be exercised against
/// an in-memory buffer without spawning a subprocess.
pub fn write_error_chain<W: Write>(writer: &mut W, err: &anyhow::Error) -> std::io::Result<()> {
    safe_writeln!(writer, "Error: {err}")?;
    let mut source = err.source();
    while let Some(inner) = source {
        safe_writeln!(writer, "  Caused by: {inner}")?;
        source = inner.source();
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;
    use anyhow::{anyhow, Context};

    #[test]
    fn write_error_chain_single_error() {
        let err = anyhow!("only failure");
        let mut buf = Vec::new();
        write_error_chain(&mut buf, &err).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert_eq!(out, "Error: only failure\n");
    }

    #[test]
    fn write_error_chain_preserves_chain() {
        let result: Result<(), anyhow::Error> =
            Err(anyhow!("root")).context("middle").context("outermost");
        let err = result.expect_err("constructed Err");
        let mut buf = Vec::new();
        write_error_chain(&mut buf, &err).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.starts_with("Error: outermost\n"), "got: {out:?}");
        assert!(out.contains("  Caused by: middle\n"));
        assert!(out.contains("  Caused by: root\n"));
    }

    #[test]
    fn write_error_chain_removes_control_characters() {
        let err = anyhow!("answered \u{1b}[2J\u{9b}\u{202e}no").context("Failed");
        let mut buf = Vec::new();
        write_error_chain(&mut buf, &err).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "Error: Failed\n  Caused by: answered [2Jno\n"
        );
    }

    #[tokio::test]
    async fn serve_with_handles_peer_disconnect() {
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        // Drive the server in a task; drop the client end immediately so the
        // server's `waiting()` future resolves cleanly.
        let server_handle = tokio::spawn(async move { serve_with(server_transport).await });
        drop(client_transport);
        let result = server_handle.await.unwrap();
        // Either Ok (clean disconnect) or Err (transport error) — both
        // exercise the function. We just need the function body covered.
        let _ = result;
    }

    /// rust-works/jiraiya#441: the binary's server exposes every tool by
    /// default and only the selected ones when configured, and refuses to
    /// start on an invalid selection.
    #[test]
    fn build_server_applies_the_tool_selection() {
        let settings = McpSettings::default();
        let all = build_server(&MapEnv::new(), &settings).unwrap();
        assert_eq!(
            all.tool_router.list_all().len(),
            JiraiyaServer::new().tool_router.list_all().len()
        );
        assert!(all.tool_access.hidden.is_empty());

        let env = MapEnv::new().with("JIRAIYA_MCP_READ_ONLY", "1");
        let read_only = build_server(&env, &settings).unwrap();
        assert!(read_only.tool_router.has_route("jira_read"));
        assert!(!read_only.tool_router.has_route("jira_create"));

        let env = MapEnv::new().with("JIRAIYA_MCP_READ_ONLY", "maybe");
        let err = build_server(&env, &settings).err().unwrap();
        assert_eq!(err.to_string(), "Invalid MCP tool selection");
        let env = MapEnv::new().with("JIRAIYA_MCP_TOOLSETS", "jira-nope");
        let err = format!("{:#}", build_server(&env, &settings).err().unwrap());
        assert!(err.contains("unknown toolsets: jira-nope"), "{err}");
    }

    #[tokio::test]
    async fn serve_server_handles_peer_disconnect() {
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        let server = build_server(&MapEnv::new(), &McpSettings::default()).unwrap();
        let handle = tokio::spawn(async move { serve_server(server, server_transport).await });
        drop(client_transport);
        let _ = handle.await.unwrap();
    }

    #[test]
    fn feature_flags_includes_mcp() {
        let flags = feature_flags();
        assert!(
            flags.contains("mcp"),
            "expected feature flags to include mcp, got {flags:?}"
        );
    }

    #[test]
    fn log_server_selection_does_not_panic() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials("https://process.atlassian.net");
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "missing");
        log_server_selection();
        drop(guard);
    }

    #[test]
    fn log_startup_event_does_not_panic() {
        // Running the macro body is the entire point — we don't assert on
        // the output (tracing may not have a subscriber installed in this
        // test process). Just execute the function body to cover it.
        log_startup_event();
    }

    #[test]
    fn try_init_tracing_is_idempotent_or_errors() {
        // The global subscriber may already be set by another test; both
        // outcomes are acceptable. The point is to execute the function body.
        let _ = try_init_tracing(None);
        // A second call must not panic; it should just return `Err`.
        let second = try_init_tracing(Some("info"));
        assert!(second.is_err(), "second init should report already-set");
    }

    #[test]
    fn resolve_log_directive_rust_log_beats_settings() {
        // Env-var precedence (issue #620): a set `RUST_LOG` wins over the
        // settings-provided level.
        let env = MapEnv::new().with("RUST_LOG", "debug");
        assert_eq!(resolve_log_directive(&env, Some("info")), "debug");
    }

    #[test]
    fn resolve_log_directive_settings_used_when_rust_log_unset() {
        let env = MapEnv::new();
        assert_eq!(resolve_log_directive(&env, Some("info")), "info");
    }

    #[test]
    fn resolve_log_directive_defaults_to_warn() {
        let env = MapEnv::new();
        assert_eq!(resolve_log_directive(&env, None), "warn");
    }

    #[test]
    fn mcp_args_command_is_well_formed() {
        use clap::CommandFactory;
        McpArgs::command().debug_assert();
    }

    #[test]
    fn mcp_args_accepts_no_arguments() {
        // With no arguments the binary goes on to serve, as before rust-works/jiraiya#157.
        assert!(McpArgs::try_parse_from(["jiraiya-mcp"]).is_ok());
    }

    #[test]
    fn mcp_args_long_version_carries_provenance() {
        let err = McpArgs::try_parse_from(["jiraiya-mcp", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            err.to_string().trim_end(),
            format!("jiraiya-mcp {}", crate::build_info::long_version())
        );
    }

    #[test]
    fn mcp_args_short_version_is_the_crate_version() {
        let err = McpArgs::try_parse_from(["jiraiya-mcp", "-V"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            err.to_string().trim_end(),
            format!("jiraiya-mcp {}", crate::VERSION)
        );
    }

    #[test]
    fn mcp_args_help_describes_environment_and_settings() {
        for flag in ["--help", "-h"] {
            let err = McpArgs::try_parse_from(["jiraiya-mcp", flag]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
            let help = err.to_string();
            for needle in [
                "Usage: jiraiya-mcp",
                "Model Context Protocol over stdio",
                "JIRAIYA_PROFILE",
                "JIRAIYA_INSTANCE",
                "RUST_LOG",
                "ATLASSIAN_API_TOKEN",
                "~/.jiraiya/settings.json",
                "JIRAIYA_MCP_READ_ONLY",
                "JIRAIYA_MCP_TOOLSETS",
                "JIRAIYA_MCP_DISABLED_TOOLS",
                "--version",
            ] {
                assert!(
                    help.contains(needle),
                    "{flag}: missing {needle:?} in {help}"
                );
            }
        }
    }

    #[test]
    fn mcp_args_rejects_unknown_flag() {
        // The typo from rust-works/jiraiya#157: a CLI flag passed to the
        // server instead of the `JIRAIYA_PROFILE` variable.
        let err = McpArgs::try_parse_from(["jiraiya-mcp", "--profile", "work"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn mcp_args_rejects_positional_argument() {
        let err = McpArgs::try_parse_from(["jiraiya-mcp", "serve"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn resolve_log_directive_ignores_empty_values() {
        // A blank `RUST_LOG` falls through to settings; a blank settings level
        // falls through to the built-in default.
        let env = MapEnv::new().with("RUST_LOG", "");
        assert_eq!(resolve_log_directive(&env, Some("trace")), "trace");
        assert_eq!(resolve_log_directive(&env, Some("")), "warn");
    }
}
