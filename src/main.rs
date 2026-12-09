use std::any::Any;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::process;
use std::time::Instant;

use clap::{CommandFactory, Parser};
use jiraiya::request_log::{self, InvocationOutcome, RequestLogContext, Source};
use jiraiya::utils::terminal::{self, LogFields};
use jiraiya::Cli;

fn main() {
    // Capture argv before clap consumes it, so the invocation record can log the
    // full command line and the resolved subcommand path.
    let argv: Vec<String> = std::env::args().collect();
    let command = resolve_command_path(&argv);

    init_tracing();
    quiet_closed_output_panics();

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
    // `None` when the command was cut short by its output being closed.
    let result = until_output_closes(|| runtime.block_on(cli.execute()));

    let (exit_code, error) = match &result {
        Some(Ok(())) => (0, None),
        Some(Err(e)) => (1, Some(format!("{e:#}"))),
        None => (CLOSED_OUTPUT_EXIT_CODE, None),
    };
    request_log::record_invocation(InvocationOutcome {
        command,
        command_line: argv,
        mcp_arguments: std::collections::BTreeMap::new(),
        exit_code,
        error,
        duration: start.elapsed(),
        context: std::collections::BTreeMap::new(),
    });

    match result {
        Some(Ok(())) => {}
        Some(Err(e)) => die(&e),
        None => process::exit(CLOSED_OUTPUT_EXIT_CODE),
    }
}

/// Exit status of a command cut short because the reader of its output went
/// away, as in `jiraiya ... | head -1`: what a shell reports for a process
/// ended by `SIGPIPE`.
const CLOSED_OUTPUT_EXIT_CODE: i32 = 141;

/// The operating system's codes for writing to a pipe nothing reads.
const CLOSED_PIPE_OS_ERRORS: &[i32] = if cfg!(windows) { &[109, 232] } else { &[32] };

/// Runs `command`, returning `None` if it stopped because its output was
/// closed: a failed `print!`, which panics, or a write error saying so. Any
/// other panic carries on.
fn until_output_closes<F>(command: F) -> Option<anyhow::Result<()>>
where
    F: FnOnce() -> anyhow::Result<()>,
{
    match panic::catch_unwind(AssertUnwindSafe(command)) {
        Ok(Err(e)) if is_closed_output_error(&e) => None,
        Ok(result) => Some(result),
        Err(payload) if is_closed_output_panic(payload.as_ref()) => None,
        Err(payload) => panic::resume_unwind(payload),
    }
}

/// Whether an error is a write to a closed pipe. Request failures are not
/// [`io::Error`]s, so they are not mistaken for one.
fn is_closed_output_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

/// Whether a panic is `print!` or `eprint!` finding its pipe closed.
fn is_closed_output_panic(payload: &(dyn Any + Send)) -> bool {
    payload.downcast_ref::<String>().is_some_and(|message| {
        message.starts_with("failed printing to ")
            && CLOSED_PIPE_OS_ERRORS
                .iter()
                .any(|code| message.ends_with(&io::Error::from_raw_os_error(*code).to_string()))
    })
}

/// Keeps the panic of a closed pipe off stderr; other panics report as usual.
fn quiet_closed_output_panics() {
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if !is_closed_output_panic(info.payload()) {
            report(info);
        }
    }));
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
        .fmt_fields(LogFields)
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
    eprint!("{}", error_report(e));
    process::exit(1);
}

/// An error and its source chain, as [`die`] prints them. An error can quote
/// what the site answered, so it passes through [`terminal::block`].
fn error_report(e: &anyhow::Error) -> String {
    let mut report = format!("Error: {e}\n");
    let mut source = e.source();
    while let Some(err) = source {
        report.push_str(&format!("  Caused by: {err}\n"));
        source = err.source();
    }
    terminal::block(&report)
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

    /// The message `println!` panics with when writing fails with `code`.
    fn print_failure(code: i32) -> String {
        format!(
            "failed printing to stdout: {}",
            io::Error::from_raw_os_error(code)
        )
    }

    #[test]
    fn a_command_stops_quietly_when_its_output_closes() {
        for code in CLOSED_PIPE_OS_ERRORS {
            let message = print_failure(*code);
            assert!(until_output_closes(|| panic::panic_any(message)).is_none());
        }
        let error = || Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
        assert!(until_output_closes(error).is_none());
    }

    #[test]
    fn other_outcomes_are_unchanged() {
        assert!(until_output_closes(|| Ok(())).unwrap().is_ok());
        let failure = until_output_closes(|| Err(io::Error::other("disk full").into()));
        assert_eq!(failure.unwrap().unwrap_err().to_string(), "disk full");
    }

    #[test]
    fn an_error_report_names_the_chain_without_control_characters() {
        let e = anyhow::anyhow!("HTTP 400: \u{1b}]0;x\u{7}no\r\u{9b}2J").context("Failed");
        assert_eq!(
            error_report(&e),
            "Error: Failed\n  Caused by: HTTP 400: ]0;xno\n2J\n"
        );
    }

    #[test]
    fn other_panics_carry_on() {
        // A print that failed for another reason, and an unrelated panic.
        for message in [print_failure(28), "broken invariant".to_string()] {
            let payload = panic::catch_unwind(|| {
                let _ = until_output_closes(|| panic::panic_any(message.clone()));
            })
            .unwrap_err();
            assert_eq!(payload.downcast_ref::<String>(), Some(&message));
        }
    }

    #[test]
    fn resolve_command_path_walks_the_subcommand_chain() {
        assert_eq!(
            resolve_command_path(&argv(&["jiraiya", "resources", "list"])),
            ["resources", "list"]
        );
        // A parse failure (here `--help`) yields an empty path.
        assert!(resolve_command_path(&argv(&["jiraiya", "--help"])).is_empty());
    }
}
