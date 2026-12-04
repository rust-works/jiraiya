//! Stopping a change made of several write requests between two of them
//! (rust-works/jiraiya#582).
//!
//! A cancelled MCP call is not aborted when it changes the site: dropping it
//! could abandon a request already sent, and nobody would know what it did.
//! A loop that writes instead asks [`requested`] before it sends its next
//! request, and stops there, saying what it had done. A request in flight is
//! waited for, but the retry loop (`utils::http`) does not send a write
//! again: it waits [`until_requested`] beside its retry delay
//! (rust-works/jiraiya#624).
//!
//! A purge, a draft discard and a comment delete cannot be undone, so each is
//! refused once a stop is requested, although it is one request
//! (rust-works/jiraiya#661). They, and the submit of a bulk delete, are asked
//! about once more as the request is handed on to be sent, past any wait for
//! an OAuth token to be refreshed (rust-works/jiraiya#710).
//!
//! The signal is the token [`scope`] puts around some work, as the MCP server
//! does around each tool call. Outside a scope, as in the CLI, which Ctrl-C
//! ends, a stop is never requested. The scope is task-local, like
//! [`crate::atlassian::warnings`]: it does not cross `tokio::spawn`.

use std::future::Future;

use tokio_util::sync::CancellationToken;

/// What a change cancelled before its first write request says.
pub(crate) const NOTHING_SUBMITTED: &str =
    "The request was cancelled before anything was submitted";

/// Why a request that a cancel left unsent was not made.
pub(crate) const NOT_SENT: &str = "the request was cancelled";

tokio::task_local! {
    static TOKEN: CancellationToken;
}

/// Runs `fut` as work that `token` asks to stop.
///
/// Not an `async fn`, which would hold `fut` twice and make a large future of
/// the command around it.
pub fn scope<F: Future>(token: CancellationToken, fut: F) -> impl Future<Output = F::Output> {
    TOKEN.scope(token, fut)
}

/// Runs `fut` to its end, whatever asks the work around it to stop: a later
/// step of a change that has made its first, which stopping would leave half
/// made.
pub fn run_to_end<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    scope(CancellationToken::new(), fut)
}

/// Whether the work in progress has been asked to stop, so that it should send
/// no further request.
#[must_use]
pub fn requested() -> bool {
    TOKEN
        .try_with(CancellationToken::is_cancelled)
        .unwrap_or(false)
}

/// Resolves once the work in progress is asked to stop, at once if it already
/// has been, so that a wait before a request can end there. Outside a
/// [`scope`], where a stop is never requested, it never resolves.
pub async fn until_requested() {
    match TOKEN.try_with(Clone::clone) {
        Ok(token) => token.cancelled_owned().await,
        Err(_) => std::future::pending().await,
    }
}

/// Work stopped by cancellation: the error it fails with, saying what was
/// done.
#[derive(Debug)]
pub struct Cancelled(pub String);

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Cancelled {}

/// What the tests of the loops that stop share.
#[cfg(test)]
pub(crate) mod test_support {
    use tokio_util::sync::CancellationToken;
    use wiremock::{Request, Respond, ResponseTemplate};

    /// Answers a request with `response`, cancelling `token` as the request
    /// arrives: the work is cancelled while that request is in flight.
    pub(crate) struct CancelOnRequest {
        pub(crate) token: CancellationToken,
        pub(crate) response: ResponseTemplate,
    }

    impl Respond for CancelOnRequest {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.token.cancel();
            self.response.clone()
        }
    }

    /// A token already cancelled.
    pub(crate) fn cancelled() -> CancellationToken {
        let token = CancellationToken::new();
        token.cancel();
        token
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_is_requested_only_by_a_cancelled_scope() {
        assert!(!requested());
        let token = CancellationToken::new();
        let (before, after) = scope(token.clone(), async {
            let before = requested();
            token.cancel();
            (before, requested())
        })
        .await;
        assert!(!before);
        assert!(after);
        assert!(!requested());
    }

    #[tokio::test]
    async fn work_run_to_its_end_is_not_asked_to_stop() {
        let token = test_support::cancelled();
        let (within, after) = scope(token, async {
            let within = run_to_end(async { requested() }).await;
            (within, requested())
        })
        .await;
        assert!(!within);
        assert!(after);
    }

    #[tokio::test]
    async fn waiting_for_a_stop_ends_with_one() {
        let token = CancellationToken::new();
        let cancel = token.clone();
        // The wait is polled first, and so is already waiting at the cancel.
        scope(token, async {
            tokio::join!(until_requested(), async { cancel.cancel() })
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn outside_a_scope_no_stop_is_waited_for() {
        let waited =
            tokio::time::timeout(std::time::Duration::from_secs(3600), until_requested()).await;
        assert!(waited.is_err());
    }

    #[test]
    fn cancelled_reads_as_its_detail() {
        let cancelled = Cancelled("nothing was submitted".to_string());
        assert_eq!(cancelled.to_string(), "nothing was submitted");
    }
}
