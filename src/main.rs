use std::process;
use std::time::Instant;

use clap::{CommandFactory, Parser};
use omni_dev::request_log::{self, InvocationOutcome, RequestLogContext, Source};
use omni_dev::Cli;

fn main() {
    // Capture argv before clap consumes it, so the invocation record can log the
    // full command line and the resolved subcommand path.
    let argv: Vec<String> = std::env::args().collect();
    let command = resolve_command_path(&argv);

    init_tracing();

    let cli = Cli::parse();

    request_log::set_global(RequestLogContext {
        invocation_id: request_log::new_id(),
        source: Source::Cli,
        mcp_tool: None,
    });

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Error: failed to start the tokio runtime: {e}");
            process::exit(1);
        }
    };

    // Time the whole command and append one invocation record after it returns.
    // Logging is best-effort and never affects the exit code.
    let start = Instant::now();
    let result = runtime.block_on(cli.execute());

    let (exit_code, error) = match &result {
        Ok(()) => (0, None),
        Err(e) => (1, Some(format!("{e:#}"))),
    };
    request_log::record_invocation(InvocationOutcome {
        command,
        command_line: argv,
        exit_code,
        error,
        duration: start.elapsed(),
    });

    if let Err(e) = result {
        die(&e);
    }
}

/// Resolves the clap subcommand path (e.g. `["jira","read"]`) by re-deriving
/// matches from argv and walking the subcommand chain. Generic — robust to new
/// subcommands — and returns an empty path if re-parsing fails.
fn resolve_command_path(argv: &[String]) -> Vec<String> {
    let mut path = Vec::new();
    let Ok(matches) = Cli::command().try_get_matches_from(argv) else {
        return path;
    };
    let mut current = &matches;
    while let Some((name, sub)) = current.subcommand() {
        path.push(name.to_string());
        current = sub;
    }
    path
}

/// The tracing filter used when `RUST_LOG` is unset or invalid.
const DEFAULT_FILTER: &str = "warn";

/// Initializes the tracing subscriber (stderr, `RUST_LOG`-driven), keeping
/// debug logs off stdout.
fn init_tracing() {
    let env_filter = std::env::var("RUST_LOG").ok();
    let (filter, rejected) = resolve_filter(env_filter.as_deref());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
    if rejected {
        tracing::warn!(
            source = "RUST_LOG",
            "invalid tracing directive; using the default filter"
        );
    }
}

/// Resolves the filter from an injected `RUST_LOG` value, reporting whether it
/// was rejected, without a global subscriber or environment mutation.
fn resolve_filter(environment: Option<&str>) -> (tracing_subscriber::EnvFilter, bool) {
    match environment.map(tracing_subscriber::EnvFilter::try_new) {
        Some(Ok(filter)) => (filter, false),
        Some(Err(_)) => (tracing_subscriber::EnvFilter::new(DEFAULT_FILTER), true),
        None => (tracing_subscriber::EnvFilter::new(DEFAULT_FILTER), false),
    }
}

/// Prints an error and its source chain to stderr, then exits non-zero.
fn die(e: &anyhow::Error) -> ! {
    eprintln!("Error: {e}");
    let mut source = e.source();
    while let Some(err) = source {
        eprintln!("  Caused by: {err}");
        source = err.source();
    }
    process::exit(1);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn tracing_filter_precedence_and_fallbacks() {
        for (env, expected, rejected) in [
            (Some("trace"), "trace", false),
            (None, "warn", false),
            (Some("["), "warn", true),
        ] {
            let (filter, was_rejected) = resolve_filter(env);
            assert_eq!(filter.to_string(), expected);
            assert_eq!(was_rejected, rejected);
        }
    }

    #[test]
    fn resolve_command_path_walks_the_subcommand_chain() {
        assert_eq!(
            resolve_command_path(&argv(&["omni-dev", "resources", "list"])),
            ["resources", "list"]
        );
        // A parse failure (here `--help`) yields an empty path.
        assert!(resolve_command_path(&argv(&["omni-dev", "--help"])).is_empty());
    }
}
