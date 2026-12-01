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
    let mcp_settings = Settings::load_mcp();
    let _ = mcp::try_init_tracing(mcp_settings.log_level.as_deref());
    mcp::log_startup_event();
    // A refused `JIRAIYA_PROFILE` or `JIRAIYA_INSTANCE` is named now, not
    // only by each call it refuses (rust-works/jiraiya#415).
    mcp::log_server_selection();
    // The tools the `JIRAIYA_MCP_*` variables and settings select
    // (rust-works/jiraiya#441); an invalid selection stops the server here.
    let served = match mcp::build_server(&SystemEnv, &mcp_settings) {
        Ok(server) => mcp::serve_server(server, stdio()).await,
        Err(e) => Err(e),
    };
    if let Err(e) = served {
        let mut stderr = std::io::stderr().lock();
        let _ = mcp::write_error_chain(&mut stderr, &e);
        process::exit(1);
    }
}
