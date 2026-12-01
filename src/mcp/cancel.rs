//! Cancellation helpers for MCP tool handlers.
//!
//! `rmcp` threads a `CancellationToken` through every tool invocation via
//! `RequestContext`. When a client disconnects or explicitly cancels a
//! request, the token fires and in-flight tool handlers should return
//! promptly.
//!
//! For async tools this is straightforward — pass the token through to
//! underlying clients that support cancellation. For blocking work (libgit2
//! calls) we wrap the `spawn_blocking` future in a `select!` with the token.
//! The OS thread itself can't be cancelled mid-flight, but the handler
//! returns early and the client sees a clean cancellation error instead of
//! waiting for the blocking call to complete.
//!
//! rmcp only fires the token: it never aborts a handler, and it drops the
//! response to a cancelled request. A tool that starts a task on the site
//! reads the token through [`TaskCall`], which `call_tool` scopes around each
//! call (rust-works/jiraiya#417).

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, Peer, RoleServer};
use tokio_util::sync::CancellationToken;

/// Error message surfaced when a request is cancelled.
const CANCELLED_MESSAGE: &str = "request cancelled";

/// Runs a blocking closure on the `tokio` blocking thread pool, returning
/// early if the cancellation token fires.
///
/// Cancellation is cooperative at the OS thread level — the blocking closure
/// continues to run to completion on the blocking pool, but its result is
/// discarded. The future returned here resolves as soon as the token fires.
///
/// The closure runs in the caller's request-log context, so any HTTP it sends
/// stays linked to the tool call that caused it (rust-works/jiraiya#406).
pub async fn spawn_blocking_cancellable<F, T>(
    token: &CancellationToken,
    f: F,
) -> Result<T, McpError>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let ctx = crate::request_log::current_context();
    let handle = tokio::task::spawn_blocking(move || crate::request_log::CTX.sync_scope(ctx, f));
    tokio::select! {
        () = token.cancelled() => Err(cancelled_error()),
        join = handle => match join {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(domain)) => Err(crate::mcp::error::tool_error(domain)),
            Err(join) => Err(crate::mcp::error::tool_error(
                anyhow::anyhow!("join error: {join}"),
            )),
        },
    }
}

/// Awaits a future, returning early if the cancellation token fires.
///
/// Use for async tool work (Atlassian, AI) where the underlying client
/// doesn't accept a cancellation token directly.
pub async fn cancellable<F, T>(token: &CancellationToken, fut: F) -> Result<T, McpError>
where
    F: Future<Output = Result<T, McpError>>,
{
    tokio::select! {
        () = token.cancelled() => Err(cancelled_error()),
        result = fut => result,
    }
}

/// Builds the `McpError` returned when a request is cancelled.
///
/// Exposed for tests and for direct use in cancellation branches of
/// `select!` invocations elsewhere.
pub fn cancelled_error() -> McpError {
    McpError::internal_error(CANCELLED_MESSAGE.to_string(), None)
}

/// Whether `err` is the error [`cancelled_error`] builds, which the server
/// returns as a JSON-RPC error rather than a tool error result (#152).
pub fn is_cancelled_error(err: &McpError) -> bool {
    err.code == rmcp::model::ErrorCode::INTERNAL_ERROR && err.message == CANCELLED_MESSAGE
}

/// [`cancelled_error`], with `detail` saying what the call had done before
/// it stopped. rmcp drops a cancelled request's response, so the detail is
/// for the request log, which records the error.
pub fn cancelled_error_with(detail: impl Into<String>) -> McpError {
    McpError::internal_error(
        CANCELLED_MESSAGE.to_string(),
        Some(serde_json::Value::String(detail.into())),
    )
}

/// A tool's work stopped by cancellation: the error it fails with, saying
/// what was done. [`tool_error_or_cancelled`] answers it with
/// [`cancelled_error_with`].
#[derive(Debug)]
pub struct Cancelled(pub String);

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Cancelled {}

/// Turns a tool's failure into its error: [`Cancelled`] into the
/// cancellation error, anything else into a tool error.
pub fn tool_error_or_cancelled(err: anyhow::Error) -> McpError {
    match err.downcast::<Cancelled>() {
        Ok(Cancelled(detail)) => cancelled_error_with(detail),
        Err(err) => crate::mcp::error::tool_error(err),
    }
}

/// What a tool that starts a task on the site needs from its MCP request.
///
/// That is the token that fires when the client cancels the call, and the
/// client's progress token, if it sent one, to tell it the task's ID before
/// waiting for the task (rust-works/jiraiya#417).
#[derive(Clone, Default)]
pub struct TaskCall {
    ct: CancellationToken,
    progress: Option<(Peer<RoleServer>, ProgressToken)>,
    /// What a cancellation left running, for the request log: rmcp drops a
    /// cancelled call's response, and the log records only this of it.
    note: Arc<Mutex<Option<String>>>,
}

tokio::task_local! {
    /// The [`TaskCall`] of the tool call in progress, which `call_tool`
    /// scopes around the dispatch.
    static TASK_CALL: TaskCall;
}

/// Runs `fut`, a tool call's dispatch, with `call` as its [`TaskCall`].
pub async fn with_task_call<F: Future>(call: TaskCall, fut: F) -> F::Output {
    TASK_CALL.scope(call, fut).await
}

impl TaskCall {
    /// The [`TaskCall`] of the tool call in progress; outside one, as when a
    /// test calls a handler directly, one that is never cancelled.
    pub fn current() -> Self {
        TASK_CALL.try_with(Self::clone).unwrap_or_default()
    }

    /// The cancellation and progress tokens of the request in `context`.
    pub fn new(context: &RequestContext<RoleServer>) -> Self {
        Self {
            ct: context.ct.clone(),
            progress: context
                .meta
                .get_progress_token()
                .map(|token| (context.peer.clone(), token)),
            note: Arc::default(),
        }
    }

    /// A call cancelled by `ct`, with no progress token.
    #[cfg(test)]
    pub(crate) fn with_token(ct: CancellationToken) -> Self {
        Self {
            ct,
            ..Self::default()
        }
    }

    /// The token that fires when the client cancels the call.
    pub fn token(&self) -> &CancellationToken {
        &self.ct
    }

    /// Refuses to submit a change once the call is cancelled, so that
    /// nothing is submitted. The submit request itself is never interrupted:
    /// then nobody could tell whether the task exists.
    pub fn check_not_cancelled(&self) -> Result<()> {
        if self.ct.is_cancelled() {
            return Err(Cancelled(
                "The request was cancelled before anything was submitted".to_string(),
            )
            .into());
        }
        Ok(())
    }

    /// Tells the client `message`, about a task just started, as a progress
    /// notification. rmcp drops a cancelled request's response, so this is
    /// how a client that cancels the wait still learns the task's ID. A
    /// client that sent no progress token is told nothing, and a failure to
    /// send is ignored: the result carries the ID too.
    pub async fn announce(&self, message: String) {
        if let Some((peer, token)) = &self.progress {
            let param = ProgressNotificationParam::new(token.clone(), 0.0).with_message(message);
            if let Err(e) = peer.notify_progress(param).await {
                tracing::debug!("failed to send a progress notification: {e}");
            }
        }
    }

    /// Records that cancellation stopped the wait for task `task_id`, which
    /// `site` (Jira or Confluence) carries on with and `status_tool` reads,
    /// and returns the result's `failure` saying so.
    pub fn stopped_waiting(&self, site: &str, status_tool: &str, task_id: &str) -> String {
        *self.note.lock().unwrap_or_else(PoisonError::into_inner) = Some(format!(
            "stopped waiting for task {task_id}, which continues on {site}"
        ));
        format!(
            "The request was cancelled, so jiraiya stopped waiting for the task. The task \
             continues on {site}: check it with `{status_tool}` and the `task_id`."
        )
    }

    /// What [`Self::stopped_waiting`] recorded, if it was called.
    pub fn note(&self) -> Option<String> {
        self.note
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Awaits `fut`, or `None` once the call is cancelled.
    pub async fn unless_cancelled<F: Future>(&self, fut: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.ct.cancelled() => None,
            output = fut => Some(output),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_blocking_returns_value_when_not_cancelled() {
        let token = CancellationToken::new();
        let value = spawn_blocking_cancellable(&token, || Ok::<_, anyhow::Error>(42))
            .await
            .unwrap();
        assert_eq!(value, 42);
    }

    #[tokio::test]
    async fn spawn_blocking_runs_in_the_callers_request_log_context() {
        use crate::request_log::{current_context, RequestLogContext, CTX};

        let token = CancellationToken::new();
        let ctx = RequestLogContext::mcp("blocking-test");
        let id = ctx.invocation_id.clone();
        let seen = CTX
            .scope(
                ctx,
                spawn_blocking_cancellable(&token, || Ok(current_context().invocation_id)),
            )
            .await
            .unwrap();
        assert_eq!(seen, id);
    }

    #[tokio::test]
    async fn spawn_blocking_returns_early_on_cancellation() {
        let token = CancellationToken::new();
        let child = token.child_token();
        // Cancel from a separate task shortly after the blocking future starts.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            token.cancel();
        });
        let result: Result<(), _> = spawn_blocking_cancellable(&child, || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            Ok(())
        })
        .await;
        let err = result.expect_err("should be cancelled");
        assert!(err.message.contains("cancelled"), "got: {}", err.message);
    }

    #[tokio::test]
    async fn spawn_blocking_surfaces_join_error_when_task_panics() {
        let token = CancellationToken::new();
        let result: Result<(), _> = spawn_blocking_cancellable(&token, || {
            panic!("blocking task panicked");
        })
        .await;
        let err = result.expect_err("panic should surface as a join error");
        assert!(
            err.message.contains("join error"),
            "expected join error, got: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn spawn_blocking_propagates_domain_error() {
        let token = CancellationToken::new();
        let result: Result<(), _> =
            spawn_blocking_cancellable(&token, || Err(anyhow::anyhow!("domain failure"))).await;
        let err = result.expect_err("should propagate error");
        assert!(err.message.contains("domain failure"));
    }

    #[tokio::test]
    async fn cancellable_returns_value_when_not_cancelled() {
        let token = CancellationToken::new();
        let value = cancellable(&token, async { Ok::<_, McpError>(7) })
            .await
            .unwrap();
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn cancellable_returns_early_on_cancellation() {
        let token = CancellationToken::new();
        let child = token.child_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            token.cancel();
        });
        // `std::future::pending()` never resolves, so `cancellable` must
        // return via the cancellation branch of the `select!`. Using
        // `pending()` (rather than a sleep-then-`Ok(())` async block) avoids
        // leaving uncovered body lines in the test source.
        let result: Result<(), _> = cancellable(&child, std::future::pending()).await;
        let err = result.expect_err("should be cancelled");
        assert!(err.message.contains("cancelled"));
    }

    #[tokio::test]
    async fn cancellable_preserves_inner_error() {
        let token = CancellationToken::new();
        let inner = McpError::invalid_params("bad".to_string(), None);
        let result: Result<(), _> =
            cancellable(&token, async move { Err::<(), _>(inner.clone()) }).await;
        let err = result.expect_err("should propagate inner error");
        assert!(err.message.contains("bad"));
    }

    #[test]
    fn cancelled_reads_as_its_detail() {
        let cancelled = Cancelled("nothing was submitted".to_string());
        assert_eq!(cancelled.to_string(), "nothing was submitted");
    }

    #[test]
    fn cancelled_error_has_expected_message() {
        let err = cancelled_error();
        assert_eq!(err.message, CANCELLED_MESSAGE);
    }
}

/// Cancellation end to end (rust-works/jiraiya#417): a real rmcp client
/// cancels a tool call, as a client does by dropping it, against mock sites.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::await_holding_lock // the env lock is held across the test's awaits
)]
mod server_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequestParams, NumberOrString, ProgressNotificationParam, ProgressToken,
        RequestParamsMeta,
    };
    use rmcp::service::{NotificationContext, RunningService, ServiceExt};
    use rmcp::{ClientHandler, RoleClient, RoleServer};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::mcp::JiraiyaServer;
    use crate::request_log::{test_sink, LogRecord, RecordKind};

    /// A client that keeps the messages of the progress notifications it
    /// hears.
    #[derive(Clone, Default)]
    struct ProgressClient(Arc<Mutex<Vec<String>>>);

    impl ClientHandler for ProgressClient {
        async fn on_progress(
            &self,
            params: ProgressNotificationParam,
            _: NotificationContext<RoleClient>,
        ) {
            self.0.lock().unwrap().extend(params.message);
        }
    }

    /// A connected client, and the server, which runs while it is held.
    async fn connect(
        client: ProgressClient,
    ) -> (
        RunningService<RoleClient, ProgressClient>,
        RunningService<RoleServer, JiraiyaServer>,
    ) {
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let (server, client) = tokio::join!(
            JiraiyaServer::new().serve(server_transport),
            client.serve(client_transport)
        );
        (client.unwrap(), server.unwrap())
    }

    fn call(tool: &str, arguments: serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new(tool.to_string())
            .with_arguments(arguments.as_object().unwrap().clone())
    }

    /// Polls until `ready` holds, for at most 30 seconds (a loaded machine
    /// can be slow).
    async fn until(what: &str, mut ready: impl FnMut() -> bool) {
        let waited = tokio::time::timeout(Duration::from_secs(30), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "timed out waiting for {what}");
    }

    /// The invocation record of the `tool` call that sent a request to
    /// `url`. Every invocation that did is looked at: a mock site's port can
    /// be one an earlier test's site had, and other tests log requests too.
    fn invocation_of(tool: &str, url: &str) -> Option<LogRecord> {
        let invocations: std::collections::BTreeSet<String> = test_sink::records_matching(|r| {
            r.kind == RecordKind::Http && r.url.as_deref().is_some_and(|u| u.starts_with(url))
        })
        .into_iter()
        .map(|r| r.invocation_id)
        .collect();
        invocations.iter().find_map(|id| {
            test_sink::records_for(id)
                .into_iter()
                .find(|r| r.kind == RecordKind::Invocation && r.mcp_tool.as_deref() == Some(tool))
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_bulk_wait_announces_the_task_and_logs_it() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/watch"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "4170"})),
            )
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/4170"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "4170", "status": "RUNNING", "progressPercent": 10,
                "totalIssueCount": 1, "processedAccessibleIssues": [],
                "failedAccessibleIssues": {}, "invalidOrInaccessibleIssueCount": 0,
                "created": 1_795_993_223_295_i64,
            })))
            .mount(&site)
            .await;
        let heard = ProgressClient::default();
        let (client, _server) = Box::pin(connect(heard.clone())).await;

        let mut params = call(
            "jira_bulk_watch",
            serde_json::json!({"keys": ["PROJ-1"], "wait": true}),
        );
        params.set_progress_token(ProgressToken(NumberOrString::Number(417)));
        // The task's ID reaches the client before the wait, so the client
        // has it when it gives up; dropping the call cancels it.
        tokio::select! {
            result = client.call_tool(params) => panic!("finished first: {result:?}"),
            () = until("the progress notification", || {
                !heard.0.lock().unwrap().is_empty()
            }) => {}
        }
        assert_eq!(
            heard.0.lock().unwrap().clone(),
            [
                "Jira bulk watch task 4170 submitted; waiting for it. Cancelling stops the wait, \
              not the task: `jira_bulk_status` reads it."
            ]
        );

        // rmcp drops the cancelled call's response; the log keeps it.
        let submit = format!("{}/rest/api/3/bulk/issues/watch", site.uri());
        until("the invocation record", || {
            invocation_of("jira_bulk_watch", &submit).is_some()
        })
        .await;
        let record = invocation_of("jira_bulk_watch", &submit).unwrap();
        assert_eq!(record.exit_code, Some(130));
        let error = record.error.unwrap();
        assert_eq!(
            error,
            "request cancelled: stopped waiting for task 4170, which continues on Jira"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_download_stops_and_is_logged_as_cancelled() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let page = serde_json::json!({
            "id": "4171", "title": "Root", "status": "current", "spaceId": "98765",
            "version": {"number": 1},
            "body": {"atlas_doc_format":
                {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
        });
        // The root lookup is answered at once, and the page's body slowly.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/4171"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&page))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&site)
            .await;
        let slow = Duration::from_millis(1000);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/4171"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(&page)
                    .set_delay(slow),
            )
            .with_priority(2)
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "S"})))
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/4171/direct-children"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&site)
            .await;
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let out = tempfile::tempdir().unwrap();

        let params = call(
            "confluence_download",
            serde_json::json!({"id": "4171", "output_dir": out.path().to_string_lossy()}),
        );
        let body_asked = || async {
            site.received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == "/wiki/api/v2/pages/4171")
                .count()
                == 2
        };
        tokio::select! {
            result = client.call_tool(params) => panic!("finished first: {result:?}"),
            () = async { while !body_asked().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            } } => {}
        }

        let root = format!("{}/wiki/api/v2/pages/4171", site.uri());
        until("the invocation record", || {
            invocation_of("confluence_download", &root).is_some()
        })
        .await;
        let record = invocation_of("confluence_download", &root).unwrap();
        assert_eq!(record.exit_code, Some(130));
        let error = record.error.unwrap();
        assert!(error.contains("request cancelled"), "{error}");
        assert!(
            error.contains("Download cancelled before any page was downloaded"),
            "{error}"
        );
        // Nothing more is asked for, and the page is never written.
        let asked = site.received_requests().await.unwrap().len();
        tokio::time::sleep(slow + Duration::from_millis(500)).await;
        assert_eq!(site.received_requests().await.unwrap().len(), asked);
        let mut written: Vec<_> = std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        written.sort();
        assert_eq!(written, ["download.log", "manifest.json"]);
    }
}
