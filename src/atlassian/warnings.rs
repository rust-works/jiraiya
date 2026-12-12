//! Warnings about content a conversion or write loses, delivered to whoever
//! ran the command.
//!
//! The JFM converter and the Confluence write checks call [`report`] wherever
//! they drop or change something the author wrote: an image title, a link left
//! off an inline node, a link `href` Confluence will replace. Where the warning
//! goes depends on the scope the call runs in:
//!
//! - inside [`collect`] (each MCP tool call), it is kept, once, and handed back
//!   with the call's output, so the server can return it in band to a client
//!   that never sees the server's stderr. It is logged as well;
//! - inside [`print_to_stderr`] (each CLI command), it is printed, once, on
//!   stderr as a `warning: …` line, like the CLI's other warnings;
//! - inside [`discard`] (a parse that only probes whether text would read as
//!   syntax), it is dropped;
//! - inside [`probe`] (a conversion repeated to learn what it says), it is
//!   handed back to the caller, and neither printed nor logged ([`observe`]
//!   reports it too);
//! - outside all of these, it is logged with [`tracing::warn!`].
//!
//! A [`note`] tells of something done that was asked for, such as an upload, and
//! is no warning. It takes the same way as a warning, apart from it: a `note: …`
//! line in the CLI, and [`collect_with_notes`] hands the notes back separately.
//!
//! The scope is task-local, like [`crate::request_log::CTX`], so concurrent
//! MCP calls each keep their own warnings. It does not cross
//! `tokio::spawn`: a conversion in a spawned task reports outside the scope.

use std::cell::RefCell;
use std::future::Future;

use crate::utils::terminal::safe_eprintln;

/// What a scope does with a reported warning.
#[derive(Debug)]
enum Sink {
    /// Keeps each distinct warning, and apart from them each note, in the
    /// order first reported.
    Collect(Vec<String>, Vec<String>),
    /// Prints each distinct warning on stderr as it is first reported, and
    /// keeps it so as not to print it again.
    Print(Vec<String>),
    /// Keeps each distinct warning without printing or logging it.
    Probe(Vec<String>),
    /// Drops every warning.
    Discard,
}

tokio::task_local! {
    static SINK: RefCell<Sink>;
}

/// Reports a warning about content that is lost or changed, through the
/// active scope (see the module documentation).
pub fn report(message: impl Into<String>) {
    let message = message.into();
    let handled = SINK.try_with(|sink| match &mut *sink.borrow_mut() {
        Sink::Collect(warnings, _) => {
            tracing::warn!("{message}");
            if !warnings.contains(&message) {
                warnings.push(message.clone());
            }
        }
        Sink::Print(printed) => {
            if !printed.contains(&message) {
                safe_eprintln!("warning: {message}");
                printed.push(message.clone());
            }
        }
        Sink::Probe(warnings) => {
            if !warnings.contains(&message) {
                warnings.push(message.clone());
            }
        }
        Sink::Discard => {}
    });
    if handled.is_err() {
        tracing::warn!("{message}");
    }
}

/// Reports something done that the caller should be told of, such as an
/// upload, through the active scope. A probe or a discarding scope drops it.
pub fn note(message: impl Into<String>) {
    let message = message.into();
    let handled = SINK.try_with(|sink| match &mut *sink.borrow_mut() {
        Sink::Collect(_, notes) => {
            tracing::info!("{message}");
            notes.push(message.clone());
        }
        Sink::Print(_) => safe_eprintln!("note: {message}"),
        Sink::Probe(_) | Sink::Discard => {}
    });
    if handled.is_err() {
        tracing::info!("{message}");
    }
}

/// Runs `future`, returning its output with the warnings it reported, each
/// once, in the order first reported.
pub async fn collect<F: Future>(future: F) -> (F::Output, Vec<String>) {
    SINK.scope(
        RefCell::new(Sink::Collect(Vec::new(), Vec::new())),
        async move {
            let output = future.await;
            (output, take_collected())
        },
    )
    .await
}

/// [`collect`], returning the notes as well, in the order reported.
pub async fn collect_with_notes<F: Future>(future: F) -> (F::Output, Vec<String>, Vec<String>) {
    SINK.scope(
        RefCell::new(Sink::Collect(Vec::new(), Vec::new())),
        async move {
            let output = future.await;
            let notes = SINK.with(|sink| match &mut *sink.borrow_mut() {
                Sink::Collect(_, notes) => std::mem::take(notes),
                Sink::Print(_) | Sink::Probe(_) | Sink::Discard => Vec::new(),
            });
            (output, take_collected(), notes)
        },
    )
    .await
}

/// Like [`collect`], for synchronous work.
pub fn collect_sync<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    SINK.sync_scope(RefCell::new(Sink::Collect(Vec::new(), Vec::new())), || {
        let output = f();
        (output, take_collected())
    })
}

/// Runs `f` with every warning it reports dropped.
///
/// It is for work whose result says only whether text would read as syntax,
/// such as the checks that decide what ADF to JFM conversion escapes: the
/// text is not being converted, so nothing it says is lost.
pub fn discard<T>(f: impl FnOnce() -> T) -> T {
    SINK.sync_scope(RefCell::new(Sink::Discard), f)
}

/// Runs `f`, returning its output with the warnings it reported, each once,
/// without printing or logging them.
///
/// It is for work that repeats a conversion to learn what that says: whatever
/// of it is worth showing, the conversion itself shows.
pub fn probe<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    SINK.sync_scope(RefCell::new(Sink::Probe(Vec::new())), || {
        let output = f();
        (output, take_collected())
    })
}

/// Runs `f`, reporting its warnings as usual, through the active scope, once
/// it returns, and returning them as well, each once.
///
/// It is for work whose caller has to know what was lost in it.
pub fn observe<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let (output, warnings) = probe(f);
    for warning in &warnings {
        report(warning.clone());
    }
    (output, warnings)
}

/// Runs `future` with each warning it reports printed on stderr as a
/// `warning: …` line.
pub async fn print_to_stderr<F: Future>(future: F) -> F::Output {
    SINK.scope(RefCell::new(Sink::Print(Vec::new())), future)
        .await
}

/// Empties the collecting scope this runs in.
fn take_collected() -> Vec<String> {
    SINK.with(|sink| match &mut *sink.borrow_mut() {
        Sink::Collect(warnings, _) | Sink::Probe(warnings) => std::mem::take(warnings),
        Sink::Print(_) | Sink::Discard => Vec::new(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn collecting_keeps_each_warning_once_in_order() {
        let (output, warnings) = collect_sync(|| {
            report("b");
            report("a");
            report(String::from("b"));
            7
        });
        assert_eq!(output, 7);
        assert_eq!(warnings, ["b", "a"]);
    }

    #[test]
    fn discarding_drops_the_warnings_of_its_own_work_only() {
        let ((), warnings) = collect_sync(|| {
            report("before");
            let output = discard(|| {
                report("probed");
                7
            });
            assert_eq!(output, 7);
            report("after");
        });
        assert_eq!(warnings, ["before", "after"]);
    }

    #[test]
    fn probing_hands_back_its_own_warnings_without_logging_them() {
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let ((), outer) = collect_sync(|| {
                let (output, probed) = probe(|| {
                    report("probed");
                    report("probed");
                    7
                });
                assert_eq!(output, 7);
                assert_eq!(probed, ["probed"]);
            });
            assert!(outer.is_empty(), "{outer:?}");
        });
        assert!(!logs.contains("probed"), "{logs}");
    }

    #[test]
    fn observing_hands_back_its_warnings_and_reports_them() {
        let (handed, reported) = collect_sync(|| {
            report("before");
            let (output, observed) = observe(|| {
                report("observed");
                report("observed");
                7
            });
            assert_eq!(output, 7);
            observed
        });
        assert_eq!(handed, ["observed"]);
        assert_eq!(reported, ["before", "observed"]);
    }

    #[test]
    fn collecting_nothing_returns_no_warnings() {
        let ((), warnings) = collect_sync(|| {});
        assert!(warnings.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn collecting_follows_the_future_across_awaits() {
        let ((), warnings) = collect(async {
            report("before");
            tokio::task::yield_now().await;
            report("after");
        })
        .await;
        assert_eq!(warnings, ["before", "after"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_scopes_keep_their_own_warnings() {
        let (a, b) = tokio::join!(
            collect(async {
                report("a");
                tokio::task::yield_now().await;
                report("a2");
            }),
            collect(async {
                tokio::task::yield_now().await;
                report("b");
            }),
        );
        assert_eq!(a.1, ["a", "a2"]);
        assert_eq!(b.1, ["b"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn printing_prints_each_warning_once_and_collects_nothing() {
        let printed = print_to_stderr(async {
            report("printed");
            report("printed");
            report("again");
            SINK.with(|sink| format!("{:?}", sink.borrow()))
        })
        .await;
        assert_eq!(printed, r#"Print(["printed", "again"])"#);
        let (taken, warnings) =
            collect_sync(|| SINK.sync_scope(RefCell::new(Sink::Print(Vec::new())), take_collected));
        assert!(taken.is_empty());
        assert!(warnings.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notes_are_kept_apart_from_warnings() {
        let ((), warnings, notes) = collect_with_notes(async {
            note("uploaded");
            report("lost");
            discard(|| note("probed"));
            let ((), probed) = probe(|| note("probed"));
            assert!(probed.is_empty(), "{probed:?}");
        })
        .await;
        assert_eq!(warnings, ["lost"]);
        assert_eq!(notes, ["uploaded"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_note_is_neither_a_warning_nor_collected_when_printed() {
        let printed = print_to_stderr(async {
            note("uploaded");
            SINK.with(|sink| format!("{:?}", sink.borrow()))
        })
        .await;
        assert_eq!(printed, "Print([])");
        let ((), warnings) = collect_sync(|| note("uploaded"));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn outside_a_scope_a_note_is_logged_as_information() {
        let logs = crate::test_support::capture_at(tracing::Level::INFO, || {
            note("logged only");
        });
        assert!(logs.contains("logged only"), "{logs}");
        assert!(logs.contains("INFO"), "{logs}");
    }

    #[test]
    fn outside_a_scope_a_warning_is_logged() {
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            report("logged only");
        });
        assert!(logs.contains("logged only"), "{logs}");
    }

    #[test]
    fn a_collected_warning_is_logged_too() {
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let ((), warnings) = collect_sync(|| report("both"));
            assert_eq!(warnings, ["both"]);
        });
        assert!(logs.contains("both"), "{logs}");
    }
}
