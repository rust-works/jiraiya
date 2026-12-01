//! Binary entry point for the jiraiya MCP server.
//!
//! Speaks the Model Context Protocol over stdio so AI assistants can
//! invoke jiraiya's business logic as MCP tools. See [ADR-0021].
//!
//! All non-trivial logic lives in `jiraiya::mcp::runtime` so it can be
//! exercised by library tests; this binary is intentionally a thin shim.
//! The command line is parsed first, so `--help`, `--version` and a usage
//! error print and exit without starting the server (rust-works/jiraiya#157).

use std::process;

use clap::Parser;
use jiraiya::mcp;
use jiraiya::mcp::runtime::McpArgs;
use jiraiya::utils::env::SystemEnv;
use jiraiya::utils::settings::Settings;
use rmcp::transport::stdio;

#[tokio::main]
async fn main() {
    // Exits on `--help`/`--version` (status 0) or an unexpected argument
    // (status 2) before settings or tracing are touched.
    let McpArgs {} = McpArgs::parse();
    // MCP defaults from `settings.json` (issue #620): the log level seeds the
    // tracing filter's fallback, but `RUST_LOG` still wins when set.
    // A settings.json whose tool selection cannot be known, because it cannot
    // be read (rust-works/jiraiya#588) or is broken and configures it
    // (rust-works/jiraiya#441), is an error, reported below.
    let mcp_settings = Settings::load_mcp_checked();
    let log_level = mcp_settings
        .as_ref()
        .ok()
        .and_then(|(settings, _)| settings.log_level.clone());
    let _ = mcp::try_init_tracing(log_level.as_deref());
    // A settings.json that is being ignored is reported now that there is
    // somewhere to log it, on stderr (rust-works/jiraiya#522).
    if let Ok((_, Some(failure))) = &mcp_settings {
        Settings::warn_bootstrap_failure(failure);
    }
    mcp::log_startup_event();
    // A refused `JIRAIYA_PROFILE` or `JIRAIYA_INSTANCE` is named now, not
    // only by each call it refuses (rust-works/jiraiya#415). Not when the
    // settings stop the server: reading them again would warn that they are
    // ignored just before the error that says otherwise.
    if mcp_settings.is_ok() {
        mcp::log_server_selection();
    }
    // The tools the `JIRAIYA_MCP_*` variables and settings select
    // (rust-works/jiraiya#441). An invalid selection, or one the server cannot
    // be sure of (rust-works/jiraiya#588), stops it here.
    let server = mcp_settings.and_then(|(settings, _)| {
        mcp::check_selection_variables(std::env::vars_os())?;
        mcp::build_server(&SystemEnv, &settings)
    });
    let served = match server {
        Ok(server) => mcp::serve_server(server, stdio()).await,
        Err(e) => Err(e),
    };
    if let Err(e) = served {
        let mut stderr = std::io::stderr().lock();
        let _ = mcp::write_error_chain(&mut stderr, &e);
        process::exit(1);
    }
}
