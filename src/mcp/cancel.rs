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
//! response to a cancelled request. So `call_tool` drops the future of a call
//! that changes nothing on the site (`changes_nothing_on_site`) once the token
//! fires: however many pages a read has left, none is asked for, and a new
//! listing needs nothing of its own (rust-works/jiraiya#506). A change has to
//! choose where it may stop: a tool that starts a task on the site reads the
//! token through [`TaskCall`], which `call_tool` scopes around each call
//! (rust-works/jiraiya#417), and a change of several requests stops between
//! two of them ([`interrupt`]), recording what it did
//! (rust-works/jiraiya#582). No change sends a request that changes the site
//! again after the cancel (rust-works/jiraiya#624), and a purge, a draft
//! discard or a comment delete is not sent at all (rust-works/jiraiya#661).
//! Those, and the submit of a bulk delete, are not sent either when the cancel
//! arrives while an OAuth token is refreshed for them
//! (rust-works/jiraiya#710).

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use rmcp::model::{JsonObject, ProgressNotificationParam, ProgressToken, Tool};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, Peer, RoleServer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::atlassian::interrupt::{self, NOTHING_SUBMITTED};

pub use crate::atlassian::interrupt::Cancelled;

/// Error message surfaced when a request is cancelled.
const CANCELLED_MESSAGE: &str = "request cancelled";

/// What the request log says of a read that cancellation stopped.
pub(crate) const READ_STOPPED: &str = "The request was cancelled, so jiraiya stopped reading: it \
     sends no further request and writes no further file";

/// The tools that read the site into local files. They are not annotated
/// read-only, since they write on this machine, but they change nothing on
/// the site. `confluence_download` is not among them: it stops itself, so
/// that it can record how far it got (rust-works/jiraiya#417).
pub(crate) const SITE_READS_TO_FILES: &[&str] = &[
    "confluence_attachment_download",
    "confluence_blog_read_to_file",
    "confluence_read_to_file",
    "jira_attachment_download",
    "jira_attachment_images",
    "jira_read_to_file",
    "jira_workflow_export_to_file",
];

/// The argument with which a tool that changes the site previews the change
/// instead.
const DRY_RUN_ARGUMENT: &str = "dry_run";

/// Whether a call of `tool` with `arguments` changes nothing on the site, so
/// that `call_tool` may drop it, wherever it is, once it is cancelled: the
/// tool is annotated read-only, or is one of [`SITE_READS_TO_FILES`], or the
/// call is a dry run.
///
/// Dropping is safe for these alone. A change dropped between two of its
/// requests would be left half made. A file these tools write is replaced in
/// one step, with no `.await` for a drop to fall in.
pub(crate) fn changes_nothing_on_site(tool: &Tool, arguments: Option<&JsonObject>) -> bool {
    let read_only = tool
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.read_only_hint)
        == Some(true);
    read_only
        || SITE_READS_TO_FILES.contains(&tool.name.as_ref())
        || arguments.and_then(|a| a.get(DRY_RUN_ARGUMENT)) == Some(&Value::Bool(true))
}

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
/// doesn't accept a cancellation token directly. Once the token has fired,
/// `fut` is not polled again, so it sends nothing more.
pub async fn cancellable<F, T>(token: &CancellationToken, fut: F) -> Result<T, McpError>
where
    F: Future<Output = Result<T, McpError>>,
{
    tokio::select! {
        biased;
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

/// Turns a tool's failure into its error: [`Cancelled`], a tool's work
/// stopped by cancellation, into [`cancelled_error_with`] what was done, and
/// anything else into a tool error.
pub fn tool_error_or_cancelled(err: anyhow::Error) -> McpError {
    match err.downcast::<Cancelled>() {
        Ok(Cancelled(detail)) => cancelled_error_with(detail),
        Err(err) => crate::mcp::error::tool_error(err),
    }
}

/// What a tool call needs from its MCP request to honour cancellation.
///
/// That is the token that fires when the client cancels the call, and the
/// client's progress token, if it sent one, to tell it the ID of a task the
/// call starts on the site before waiting for the task
/// (rust-works/jiraiya#417).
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

/// Runs `fut`, a tool call's dispatch, with `call` as its [`TaskCall`], and
/// its token as what stops a change between two requests
/// ([`interrupt::requested`]).
pub async fn with_task_call<F: Future>(call: TaskCall, fut: F) -> F::Output {
    let token = call.ct.clone();
    TASK_CALL.scope(call, interrupt::scope(token, fut)).await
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
            return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
        }
        Ok(())
    }

    /// Runs `reads`, everything a change reads before it submits anything
    /// (the pages of a JQL selection among them), and drops them once the
    /// call is cancelled: no further page is asked for, and the call is
    /// refused as [`Self::check_not_cancelled`] refuses it
    /// (rust-works/jiraiya#506). `reads` must change nothing on the site.
    pub async fn read_before_submitting<T>(
        &self,
        reads: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.unless_cancelled(reads)
            .await
            .unwrap_or_else(|| Err(Cancelled(NOTHING_SUBMITTED.to_string()).into()))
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
        self.record(format!(
            "stopped waiting for task {task_id}, which continues on {site}"
        ));
        format!(
            "The request was cancelled, so jiraiya stopped waiting for the task. The task \
             continues on {site}: check it with `{status_tool}` and the `task_id`."
        )
    }

    /// Notes `done`, what the call did, for the request log should the call be
    /// cancelled: rmcp then drops the response, which says it. A change of
    /// several requests notes it once it has sent its last
    /// (rust-works/jiraiya#582). The token is not asked here, since a cancel
    /// can still arrive before the call is recorded.
    pub fn record(&self, done: String) {
        *self.note.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
    }

    /// What [`Self::stopped_waiting`] or [`Self::record`] noted, if either
    /// did.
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

    /// rust-works/jiraiya#506: only a call that changes nothing on the site
    /// may be dropped.
    #[test]
    fn only_a_call_that_changes_nothing_on_the_site_is_droppable() {
        let server = crate::mcp::JiraiyaServer::new();
        let droppable = |name: &str, arguments: serde_json::Value| {
            changes_nothing_on_site(server.tool_router.get(name).unwrap(), arguments.as_object())
        };
        let none = serde_json::json!({});
        for read in ["jira_search", "confluence_space_pages", "jira_read_many"] {
            assert!(droppable(read, none.clone()), "{read}");
        }
        for read in SITE_READS_TO_FILES {
            assert!(droppable(read, none.clone()), "{read}");
        }
        for change in ["jira_transition", "jira_bulk_watch", "confluence_download"] {
            assert!(!droppable(change, none.clone()), "{change}");
        }
        // A dry run changes nothing; only `true` makes a call one.
        assert!(droppable(
            "jira_bulk_watch",
            serde_json::json!({"dry_run": true})
        ));
        for dry_run in [serde_json::json!(false), serde_json::json!("true")] {
            assert!(!droppable(
                "jira_bulk_watch",
                serde_json::json!({ "dry_run": dry_run })
            ));
        }
        assert!(!changes_nothing_on_site(
            server.tool_router.get("jira_transition").unwrap(),
            None
        ));
    }

    /// rust-works/jiraiya#506: a tool that writes only files on this machine
    /// reads the site, so it has to be in [`SITE_READS_TO_FILES`] (or stop
    /// itself, as `confluence_download` does) for its call to be dropped when
    /// cancelled. A new download or `*_to_file` tool fails this until it is.
    #[test]
    fn every_tool_that_writes_local_files_says_how_it_stops() {
        let tools = crate::mcp::JiraiyaServer::new().tool_router.list_all();
        let mut writers: Vec<&str> = tools
            .iter()
            .filter(|tool| {
                ["output_file", "output_dir", "output_path"]
                    .iter()
                    .any(|param| {
                        tool.input_schema
                            .get("properties")
                            .is_some_and(|properties| properties.get(param).is_some())
                    })
            })
            .map(|tool| tool.name.as_ref())
            .collect();
        writers.sort_unstable();
        let mut known: Vec<&str> = SITE_READS_TO_FILES.to_vec();
        known.push("confluence_download");
        known.sort_unstable();
        assert_eq!(writers, known);
    }

    #[tokio::test]
    async fn reads_before_a_submit_return_what_they_read() {
        let value = TaskCall::default()
            .read_before_submitting(async { Ok(5) })
            .await
            .unwrap();
        assert_eq!(value, 5);
    }

    /// rust-works/jiraiya#506: once cancelled, nothing more is read, and the
    /// change is refused.
    #[tokio::test]
    async fn reads_before_a_submit_are_not_started_once_cancelled() {
        let ct = CancellationToken::new();
        ct.cancel();
        // A read that was polled at all would answer, as it is ready.
        let err = TaskCall::with_token(ct)
            .read_before_submitting(std::future::ready(Ok(())))
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled before anything was submitted"
        );
    }

    /// rust-works/jiraiya#582: a cancel can arrive after a change has noted
    /// what it did, and before the call is recorded.
    #[test]
    fn what_a_change_did_is_noted_before_any_cancel() {
        let call = TaskCall::default();
        call.record("done".to_string());
        assert_eq!(call.note(), Some("done".to_string()));
    }

    #[tokio::test]
    async fn the_call_s_token_is_what_stops_a_change() {
        let ct = CancellationToken::new();
        ct.cancel();
        let stop = with_task_call(TaskCall::with_token(ct), async { interrupt::requested() }).await;
        assert!(stop);
    }

    #[test]
    fn cancelled_error_has_expected_message() {
        let err = cancelled_error();
        assert_eq!(err.message, CANCELLED_MESSAGE);
    }
}

/// Cancellation end to end (rust-works/jiraiya#417, #506): a real rmcp
/// client cancels a call, as a client does by dropping it, against mock sites.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::await_holding_lock // the env lock is held across the test's awaits
)]
mod server_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequestParams, NumberOrString, ProgressNotificationParam, ProgressToken,
        ReadResourceRequestParams, RequestParamsMeta,
    };
    use rmcp::service::{NotificationContext, RunningService, ServiceExt};
    use rmcp::{ClientHandler, RoleClient, RoleServer};
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::jira_clone::test_mocks::mount_plain_clone;
    use crate::mcp::JiraiyaServer;
    use crate::request_log::{test_sink, LogRecord, RecordKind};
    use crate::utils::http::ABANDONED;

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

    /// The invocation records of the `tool` calls that sent a request to
    /// `url`. Every invocation that did is looked at: a mock site's port can
    /// be one an earlier test's site had, and other tests log requests too.
    fn invocations_of(tool: &str, url: &str) -> Vec<LogRecord> {
        let invocations: std::collections::BTreeSet<String> = test_sink::records_matching(|r| {
            r.kind == RecordKind::Http && r.url.as_deref().is_some_and(|u| u.starts_with(url))
        })
        .into_iter()
        .map(|r| r.invocation_id)
        .collect();
        invocations
            .iter()
            .filter_map(|id| {
                test_sink::records_for(id).into_iter().find(|r| {
                    r.kind == RecordKind::Invocation && r.mcp_tool.as_deref() == Some(tool)
                })
            })
            .collect()
    }

    /// The first of [`invocations_of`].
    fn invocation_of(tool: &str, url: &str) -> Option<LogRecord> {
        invocations_of(tool, url).into_iter().next()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_bulk_wait_announces_the_task_and_logs_it() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        crate::test_support::mount_named_keys(&site).await;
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
        assert_eq!(record.mcp_arguments["keys"], serde_json::json!(["PROJ-1"]));
        assert_eq!(record.mcp_arguments["wait"], true);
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

    // ── paging reads (rust-works/jiraiya#506) ──────────────────────────────

    /// How long a mock site takes to answer one page.
    const PAGE: Duration = Duration::from_millis(200);

    /// How long a mock site holds the one request a test cancels during:
    /// longer than the cancel takes to arrive, even on a loaded machine.
    const HELD: Duration = Duration::from_secs(2);

    /// A listing that never ends: each request is answered, slowly, with one
    /// more item and the way to the next page.
    struct Endless {
        page: fn(usize) -> Value,
        served: AtomicUsize,
    }

    impl Respond for Endless {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            let n = self.served.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200)
                .set_body_json((self.page)(n))
                .set_delay(PAGE)
        }
    }

    /// Answers `verb endpoint` with the endless listing whose `n`th page is
    /// `page(n)`.
    async fn mount_endless(
        site: &MockServer,
        verb: &str,
        endpoint: &str,
        page: fn(usize) -> Value,
    ) {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(Endless {
                page,
                served: AtomicUsize::new(0),
            })
            .mount(site)
            .await;
    }

    /// Answers `verb endpoint` with `body` after `delay`.
    async fn mount(site: &MockServer, verb: &str, endpoint: &str, body: Value, delay: Duration) {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(body)
                    .set_delay(delay),
            )
            .mount(site)
            .await;
    }

    /// How many requests `site` has had for `endpoint`, or at all for `None`.
    async fn requests(site: &MockServer, endpoint: Option<&str>) -> usize {
        site.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| endpoint.is_none_or(|e| r.url.path() == e))
            .count()
    }

    /// Waits until `site` has had `count` requests for `endpoint`.
    async fn asked(site: &MockServer, endpoint: &str, count: usize) {
        let waited = tokio::time::timeout(Duration::from_secs(30), async {
            while requests(site, Some(endpoint)).await < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "{endpoint} was not asked {count} times");
    }

    /// Finds the invocation record of a `tool` call, made from now on, that
    /// sends a request to `url`.
    fn next_invocation<'a>(tool: &'a str, url: &'a str) -> impl Fn() -> Option<LogRecord> + 'a {
        // Calls an earlier test made to a site on the same port.
        let earlier = invocations_of(tool, url);
        move || {
            invocations_of(tool, url)
                .into_iter()
                .find(|r| earlier.iter().all(|e| e.invocation_id != r.invocation_id))
        }
    }

    /// Calls `tool` and cancels it once `site` has had `count` requests for
    /// `endpoint`. Returns the call's invocation record, having checked that
    /// no request reaches the site, or the request log, after the cancel. An
    /// earlier request of the call must have been answered, as the record is
    /// found by it.
    async fn cancel_while_paging(
        site: &MockServer,
        tool: &str,
        arguments: Value,
        endpoint: &str,
        count: usize,
    ) -> LogRecord {
        let url = format!("{}/", site.uri());
        let this_call = next_invocation(tool, &url);
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let finished = tokio::select! {
            result = client.call_tool(call(tool, arguments)) => Some(result),
            () = asked(site, endpoint, count) => None,
        };
        assert!(finished.is_none(), "{tool} finished first: {finished:?}");
        until("the invocation record", || this_call().is_some()).await;
        let record = this_call().unwrap();

        // A page sent as the cancel arrived may still be on its way.
        tokio::time::sleep(PAGE * 3).await;
        let sent = requests(site, None).await;
        tokio::time::sleep(PAGE * 5).await;
        assert_eq!(requests(site, None).await, sent, "{tool} went on paging");
        let logged = test_sink::records_for(&record.invocation_id);
        assert_eq!(
            logged.last().map(|r| r.kind),
            Some(RecordKind::Invocation),
            "{tool} logged a request after the cancel"
        );
        record
    }

    fn search_page(n: usize) -> Value {
        json!({
            "issues": [{"id": n.to_string(), "key": format!("PROJ-{n}"),
                        "fields": {"summary": "s"}}],
            "nextPageToken": format!("page-{n}"),
        })
    }

    async fn mount_valid_jql(site: &MockServer) {
        mount(
            site,
            "POST",
            "/rest/api/3/jql/parse",
            json!({"queries": [{"query": "q", "structure": {}}]}),
            Duration::ZERO,
        )
        .await;
    }

    /// Each way jiraiya pages (a page token, `startAt`, a next-page link)
    /// stops at the cancel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_listing_asks_for_no_more_pages() {
        type Case = (
            &'static str,
            Value,
            &'static str,
            &'static str,
            fn(usize) -> Value,
        );
        let cases: [Case; 4] = [
            (
                "jira_search",
                json!({"jql": "project = PROJ", "limit": 0}),
                "POST",
                "/rest/api/3/search/jql",
                search_page,
            ),
            (
                "jira_changelog",
                json!({"key": "PROJ-1", "limit": 0}),
                "GET",
                "/rest/api/3/issue/PROJ-1/changelog",
                |n| {
                    json!({
                        "values": [{"id": n.to_string(), "created": "2026-01-01T00:00:00.000+0000",
                                    "items": []}],
                        "total": 100_000, "isLast": false
                    })
                },
            ),
            (
                "confluence_search",
                json!({"cql": "type = page", "limit": 0}),
                "GET",
                "/wiki/rest/api/search",
                |n| {
                    json!({
                        "results": [{"content": {"id": n.to_string(), "type": "page",
                                                 "title": "t"}}],
                        "_links": {"next": format!("/rest/api/search?cursor=c{n}")}
                    })
                },
            ),
            (
                "confluence_space_pages",
                json!({"space": "SPACE", "limit": 0}),
                "GET",
                "/wiki/api/v2/spaces/98765/pages",
                |n| {
                    json!({
                        "results": [{"id": n.to_string(), "title": "t", "status": "current"}],
                        "_links": {"next":
                            format!("/wiki/api/v2/spaces/98765/pages?cursor=c{n}")}
                    })
                },
            ),
        ];
        let guard = EnvGuard::take();
        for (tool, arguments, verb, endpoint, page) in cases {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount_valid_jql(&site).await;
            mount(
                &site,
                "GET",
                "/wiki/api/v2/spaces",
                json!({"results": [{"id": "98765", "key": "SPACE", "name": "n",
                                    "type": "global", "status": "current"}]}),
                Duration::ZERO,
            )
            .await;
            mount_endless(&site, verb, endpoint, page).await;

            let record = cancel_while_paging(&site, tool, arguments, endpoint, 3).await;

            assert_eq!(record.exit_code, Some(130), "{tool}");
            let error = record.error.unwrap();
            assert!(error.contains("request cancelled"), "{tool}: {error}");
            assert!(error.contains("stopped reading"), "{tool}: {error}");
        }
    }

    /// The tools that change the issues a `jql` query selects, with arguments
    /// that get each as far as running the query.
    fn changes_by_jql() -> [(&'static str, Value); 7] {
        let jql = "project = PROJ";
        [
            (
                "jira_move",
                json!({"jql": jql, "project": "OTHER", "issue_type": "Task", "confirm": true}),
            ),
            (
                "jira_bulk_transition",
                json!({"jql": jql, "transition": "Done", "confirm": true}),
            ),
            (
                "jira_bulk_edit",
                json!({"jql": jql, "set_fields": {"Labels": "a"}, "confirm": true}),
            ),
            (
                "jira_bulk_delete",
                json!({"jql": jql, "confirm": true, "expected_issue_count": 1}),
            ),
            (
                "jira_archive",
                json!({"jql": jql, "confirm": true, "expected_issue_count": 1}),
            ),
            ("jira_bulk_watch", json!({"jql": jql})),
            ("jira_bulk_unwatch", json!({"jql": jql})),
        ]
    }

    /// A change selecting by `jql` stops paging through the selection, and
    /// submits nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_selection_asks_for_no_more_pages_and_submits_nothing() {
        let guard = EnvGuard::take();
        for (tool, arguments) in changes_by_jql() {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount_valid_jql(&site).await;
            let search = "/rest/api/3/search/jql";
            mount_endless(&site, "POST", search, search_page).await;

            let record = cancel_while_paging(&site, tool, arguments, search, 3).await;

            assert_eq!(record.exit_code, Some(130), "{tool}");
            assert_eq!(
                record
                    .error
                    .as_deref()
                    .map(|e| e.contains("cancelled before anything was submitted")),
                Some(true),
                "{tool}: {:?}",
                record.error
            );
            let submitted = site.received_requests().await.unwrap().iter().any(|r| {
                r.url.path().starts_with("/rest/api/3/bulk")
                    || r.url.path() == "/rest/api/3/issue/archive"
                        && matches!(r.method.as_str(), "POST" | "PUT")
            });
            assert!(!submitted, "{tool} submitted");
        }
    }

    /// A new tool that changes what a `jql` query selects has to stop paging
    /// too, so it belongs in [`changes_by_jql`] (and its reads under
    /// [`super::TaskCall::read_before_submitting`]).
    #[test]
    fn every_change_that_takes_jql_is_covered() {
        // These store the query rather than run it.
        let stored = ["jira_filter_create", "jira_filter_update"];
        let tools = JiraiyaServer::new().tool_router.list_all();
        let mut taking: Vec<&str> = tools
            .iter()
            .filter(|tool| {
                tool.annotations.as_ref().and_then(|a| a.read_only_hint) != Some(true)
                    && tool
                        .input_schema
                        .get("properties")
                        .is_some_and(|properties| properties.get("jql").is_some())
            })
            .map(|tool| tool.name.as_ref())
            .filter(|name| !stored.contains(name))
            .collect();
        taking.sort_unstable();
        let mut covered: Vec<&str> = changes_by_jql().iter().map(|(tool, _)| *tool).collect();
        covered.sort_unstable();
        assert_eq!(taking, covered);
    }

    /// A page whose body is an empty document, in the space `98765`.
    fn confluence_page() -> Value {
        json!({
            "id": "5061", "title": "Root", "status": "current", "spaceId": "98765",
            "version": {"number": 1},
            "body": {"atlas_doc_format":
                {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
        })
    }

    /// A read that writes a file is dropped too: no file is written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_read_to_a_file_writes_nothing() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/wiki/api/v2/pages/5061";
        let space = "/wiki/api/v2/spaces/98765";
        mount(&site, "GET", endpoint, confluence_page(), Duration::ZERO).await;
        mount(&site, "GET", space, json!({"key": "S"}), HELD).await;
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("page.md");

        // Cancelled during the space lookup, the last request before the file
        // is written.
        let record = cancel_while_paging(
            &site,
            "confluence_read_to_file",
            json!({"id": "5061", "output_file": file.to_string_lossy()}),
            space,
            1,
        )
        .await;
        assert_eq!(record.exit_code, Some(130));
        assert!(!file.exists());
    }

    /// A cancelled resource read asks for nothing more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_resource_read_stops() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/wiki/api/v2/pages/5062";
        mount(&site, "GET", endpoint, confluence_page(), HELD).await;
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let params = ReadResourceRequestParams::new("confluence://page/5062");
        tokio::select! {
            result = client.read_resource(params) => panic!("finished first: {result:?}"),
            () = asked(&site, endpoint, 1) => {}
        }
        // Past the page's answer, after which the read would look up its
        // space.
        tokio::time::sleep(HELD + PAGE * 5).await;
        assert_eq!(requests(&site, None).await, 1);
    }

    /// A dry run changes nothing, so it is dropped while its request is still
    /// unanswered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_dry_run_is_dropped() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issueLink/10";
        // Longer than the test waits for the record.
        mount(&site, "GET", endpoint, json!({}), Duration::from_secs(120)).await;
        let url = format!("{}{endpoint}", site.uri());
        let this_call = next_invocation("jira_link_remove", &url);
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let params = call(
            "jira_link_remove",
            json!({"link_id": "10", "dry_run": true}),
        );
        tokio::select! {
            result = client.call_tool(params) => panic!("finished first: {result:?}"),
            () = asked(&site, endpoint, 1) => {}
        }
        // The request was never answered: the record of it as abandoned is
        // what the invocation is found by (rust-works/jiraiya#583).
        until("the invocation record", || this_call().is_some()).await;
        let record = this_call().unwrap();
        assert_eq!(record.exit_code, Some(130));
        let error = record.error.unwrap();
        assert!(error.contains("stopped reading"), "{error}");
        let logged = test_sink::records_for(&record.invocation_id);
        let kinds: Vec<_> = logged.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [RecordKind::Http, RecordKind::Invocation]);
        assert_eq!(logged[0].url.as_deref(), Some(url.as_str()));
        assert_eq!(logged[0].mcp_tool.as_deref(), Some("jira_link_remove"));
        assert_eq!(logged[0].status_code, None);
        assert_eq!(logged[0].error.as_deref(), Some(ABANDONED));
    }

    /// A change is not dropped: cancelled while it reads, it still goes
    /// through, as it did before reads were dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_change_is_still_made() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issue/PROJ-1/transitions";
        mount(
            &site,
            "GET",
            endpoint,
            json!({"transitions": [{"id": "31", "name": "Done"}]}),
            HELD,
        )
        .await;
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&site)
            .await;
        let url = format!("{}{endpoint}", site.uri());
        let this_call = next_invocation("jira_transition", &url);
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let params = call(
            "jira_transition",
            json!({"key": "PROJ-1", "transition": "Done"}),
        );
        tokio::select! {
            result = client.call_tool(params) => panic!("finished first: {result:?}"),
            () = asked(&site, endpoint, 1) => {}
        }
        asked(&site, endpoint, 2).await;
        until("the invocation record", || this_call().is_some()).await;
        // Recorded as cancelled, so the cancel arrived before the call ended.
        assert_eq!(this_call().unwrap().exit_code, Some(130));
    }

    // ── changes of several requests (rust-works/jiraiya#582) ───────────────

    /// Answers the read of page 12345's labels, which a label change makes
    /// first, to tell what the ID is.
    async fn mount_page_labels(site: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(site)
            .await;
    }

    /// Answers `verb endpoint` with `response` at once `quick` times, and from
    /// then on after [`HELD`]. Mounted before other mocks of the endpoint, it
    /// answers in their place.
    async fn mount_held_after(
        site: &MockServer,
        verb: &str,
        endpoint: &str,
        quick: u64,
        response: ResponseTemplate,
    ) {
        if quick > 0 {
            Mock::given(method(verb))
                .and(path(endpoint))
                .respond_with(response.clone())
                .up_to_n_times(quick)
                .mount(site)
                .await;
        }
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(response.set_delay(HELD))
            .mount(site)
            .await;
    }

    /// Calls `tool`, and cancels it while `site` holds the `count`th request
    /// for `endpoint`. Returns what the call's record says, having checked that
    /// the endpoint was asked no more, and that the request in flight at the
    /// cancel was waited for and logged.
    async fn cancel_while_writing(
        site: &MockServer,
        tool: &str,
        arguments: Value,
        endpoint: &str,
        count: usize,
    ) -> String {
        let url = format!("{}/", site.uri());
        let this_call = next_invocation(tool, &url);
        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let finished = tokio::select! {
            result = client.call_tool(call(tool, arguments)) => Some(result),
            () = asked(site, endpoint, count) => None,
        };
        assert!(finished.is_none(), "{tool} finished first: {finished:?}");
        until("the invocation record", || this_call().is_some()).await;
        let record = this_call().unwrap();

        // The call has ended, so it can send nothing more.
        assert_eq!(requests(site, Some(endpoint)).await, count, "{tool}");
        let logged = test_sink::records_for(&record.invocation_id)
            .iter()
            .filter(|r| {
                r.kind == RecordKind::Http
                    && r.url
                        .as_deref()
                        .and_then(|u| u.split('?').next())
                        .is_some_and(|u| u.ends_with(endpoint))
            })
            .count();
        assert_eq!(logged, count, "{tool} did not log every request");
        assert_eq!(record.exit_code, Some(130), "{tool}");
        let error = record.error.unwrap();
        assert!(error.contains("request cancelled"), "{tool}: {error}");
        error
    }

    fn created_issue(key: &str) -> ResponseTemplate {
        ResponseTemplate::new(201).set_body_json(json!({
            "id": "100", "key": key, "self": format!("https://example.atlassian.net/{key}")
        }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_bulk_create_creates_no_further_issue() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issue";
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(created_issue("PROJ-1"))
            .up_to_n_times(1)
            .mount(&site)
            .await;
        mount_held_after(&site, "POST", endpoint, 0, created_issue("PROJ-2")).await;

        let spec = |alias: &str| json!({"alias": alias, "project": "PROJ", "summary": alias});
        let arguments = json!({
            "issues": [spec("a"), spec("b"), spec("c")],
            "links": [{"link_type": "Blocks", "inward": "a", "outward": "b"}],
        });
        let error = cancel_while_writing(&site, "jira_bulk_create", arguments, endpoint, 2).await;

        assert!(
            error.contains(
                "Issues: 2 of 3 created (a=PROJ-1, b=PROJ-2), 0 failed, 1 not sent. \
                 Links: 0 of 1 made, 0 failed or skipped, 1 not sent."
            ),
            "{error}"
        );
        assert_eq!(requests(&site, Some("/rest/api/3/issueLink")).await, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_clone_makes_no_further_write() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issue";
        mount_held_after(&site, "POST", endpoint, 0, created_issue("PROJ-10")).await;
        mount_plain_clone(&site, 201, 201).await;

        let arguments = json!({"key": "PROJ-1"});
        let error = cancel_while_writing(&site, "jira_clone", arguments, endpoint, 1).await;

        assert!(
            error.contains(
                "Created PROJ-10 as a clone of PROJ-1. Not done: link PROJ-10 Cloners PROJ-1 \
                 was not made: the request was cancelled"
            ),
            "{error}"
        );
        assert_eq!(requests(&site, Some("/rest/api/3/issueLink")).await, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_clone_cancelled_while_planning_creates_nothing() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issue/PROJ-1/editmeta";
        let editmeta = ResponseTemplate::new(200).set_body_json(json!({"fields": {}}));
        mount_held_after(&site, "GET", endpoint, 0, editmeta).await;
        mount_plain_clone(&site, 201, 201).await;
        let url = format!("{}/", site.uri());
        let this_call = next_invocation("jira_clone", &url);

        let (client, _server) = Box::pin(connect(ProgressClient::default())).await;
        let finished = tokio::select! {
            result = client.call_tool(call("jira_clone", json!({"key": "PROJ-1"}))) => Some(result),
            () = asked(&site, endpoint, 1) => None,
        };
        assert!(finished.is_none(), "finished first: {finished:?}");
        until("the invocation record", || this_call().is_some()).await;

        let error = this_call().unwrap().error.unwrap();
        assert!(
            error.contains("cancelled before anything was submitted"),
            "{error}"
        );
        assert_eq!(requests(&site, Some("/rest/api/3/issue")).await, 0);
    }

    /// A close cancelled while its `POST` is in flight still moves the open
    /// issues, so the record says what became of the move.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_sprint_close_records_what_became_of_the_move() {
        for (moved, recorded) in [
            (204, "Closed sprint 1; 1 of 1 open issues moved"),
            (
                400,
                "Sprint 1 is closed, but its open issues were not all moved to sprint 2",
            ),
        ] {
            let guard = EnvGuard::take();
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            let endpoint = "/rest/agile/1.0/sprint/1";
            let closed = ResponseTemplate::new(200).set_body_json(json!({}));
            mount_held_after(&site, "POST", endpoint, 0, closed).await;
            Mock::given(method("POST"))
                .and(path("/rest/agile/1.0/sprint/2/issue"))
                .respond_with(ResponseTemplate::new(moved))
                .expect(1)
                .mount(&site)
                .await;
            crate::test_support::sprint::mount_closing_site(&site).await;

            let arguments = json!({"sprint_id": 1, "confirm": true});
            // The sprint's `GET` and then its `POST`, which share the path.
            let error =
                cancel_while_writing(&site, "jira_sprint_close", arguments, endpoint, 2).await;

            assert!(error.contains(recorded), "{error}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_batched_move_sends_no_further_batch() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/agile/1.0/sprint/10/issue";
        mount_held_after(&site, "POST", endpoint, 1, ResponseTemplate::new(204)).await;

        let keys: Vec<String> = (1..=120).map(|n| format!("PROJ-{n}")).collect();
        let arguments = json!({"sprint_id": 10, "issue_keys": keys});
        let error = cancel_while_writing(&site, "jira_sprint_add", arguments, endpoint, 2).await;

        assert!(
            error.contains("100 of 120 issues were already added to sprint 10"),
            "{error}"
        );
        assert!(error.contains("the other 20 were not sent"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_label_removal_tries_no_further_label() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/wiki/rest/api/content/12345/label";
        // Only a label that is on the page is removed.
        let on = ["a", "b", "c"].map(|name| json!({"name": name, "id": name, "prefix": "global"}));
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": on})))
            .mount(&site)
            .await;
        mount_held_after(&site, "DELETE", endpoint, 1, ResponseTemplate::new(204)).await;

        let arguments = json!({"id": "12345", "labels": ["a", "b", "c"], "confirm": true});
        let error =
            cancel_while_writing(&site, "confluence_label_remove", arguments, endpoint, 2).await;

        assert!(
            error.contains("Removed: a, b. Not removed: none. Not tried: c"),
            "{error}"
        );
    }

    /// A cancel that arrives during the last request leaves nothing to stop;
    /// the record still says what was done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_cancelled_during_its_last_request_records_what_it_did() {
        let guard = EnvGuard::take();
        let backlog = (
            "jira_backlog_add",
            json!({"issue_keys": ["PROJ-1", "PROJ-2"]}),
            "/rest/agile/1.0/backlog/issue",
            ResponseTemplate::new(204),
            "2 of 2 issues succeeded",
        );
        let labels = (
            "confluence_label_add",
            json!({"id": "12345", "labels": ["news"]}),
            "/wiki/rest/api/content/12345/label",
            ResponseTemplate::new(200).set_body_json(json!({"results": []})),
            "Added news to page 12345",
        );
        for (tool, arguments, endpoint, response, expected) in [backlog, labels] {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount_page_labels(&site).await;
            mount_held_after(&site, "POST", endpoint, 0, response).await;

            let error = cancel_while_writing(&site, tool, arguments, endpoint, 1).await;

            assert!(error.contains(expected), "{tool}: {error}");
        }
    }

    // ── writes not sent again (rust-works/jiraiya#624) ─────────────────────

    /// A rate limit asking for a wait longer than [`until`] would wait for
    /// the call's record, were the wait not given up.
    fn rate_limited() -> ResponseTemplate {
        ResponseTemplate::new(429).insert_header("Retry-After", "45")
    }

    /// Answers `verb endpoint` with `first` `quick` times, and then with
    /// [`rate_limited`].
    async fn mount_limited_after(
        site: &MockServer,
        verb: &str,
        endpoint: &str,
        quick: u64,
        first: ResponseTemplate,
    ) {
        if quick > 0 {
            Mock::given(method(verb))
                .and(path(endpoint))
                .respond_with(first)
                .up_to_n_times(quick)
                .mount(site)
                .await;
        }
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(rate_limited())
            .mount(site)
            .await;
    }

    const NOT_SENT_AGAIN: &str =
        "HTTP 429: the request was cancelled, so jiraiya did not send it again";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_rate_limited_write_is_not_sent_again() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/agile/1.0/backlog/issue";
        mount_limited_after(&site, "POST", endpoint, 0, rate_limited()).await;

        let arguments = json!({"issue_keys": ["PROJ-1"]});
        let error = cancel_while_writing(&site, "jira_backlog_add", arguments, endpoint, 1).await;

        assert!(error.contains(NOT_SENT_AGAIN), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_rate_limited_batch_is_not_sent_again() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/agile/1.0/sprint/10/issue";
        mount_limited_after(&site, "POST", endpoint, 1, ResponseTemplate::new(204)).await;

        let keys: Vec<String> = (1..=120).map(|n| format!("PROJ-{n}")).collect();
        let arguments = json!({"sprint_id": 10, "issue_keys": keys});
        let error = cancel_while_writing(&site, "jira_sprint_add", arguments, endpoint, 2).await;

        assert!(
            error.contains("50 of 120 issues were already added to sprint 10"),
            "{error}"
        );
        assert!(error.contains(NOT_SENT_AGAIN), "{error}");
    }

    /// A report that goes on past a failure records the request that was not
    /// sent again beside what was made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_bulk_create_records_the_issue_not_sent_again() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/rest/api/3/issue";
        mount_limited_after(&site, "POST", endpoint, 1, created_issue("PROJ-1")).await;

        let spec = |alias: &str| json!({"alias": alias, "project": "PROJ", "summary": alias});
        let arguments = json!({"issues": [spec("a"), spec("b"), spec("c")]});
        let error = cancel_while_writing(&site, "jira_bulk_create", arguments, endpoint, 2).await;

        assert!(
            error.contains("Issues: 1 of 3 created (a=PROJ-1), 1 failed, 1 not sent."),
            "{error}"
        );
        assert!(
            error.contains("Failures: issue 2: ") && error.contains(NOT_SENT_AGAIN),
            "{error}"
        );
    }

    // ── delete with purge (rust-works/jiraiya#625) ─────────────────────────

    /// The delete tools of pages and blog posts, with the endpoint each reads
    /// and deletes, and what it calls the content.
    const CONTENT_DELETES: [(&str, &str, &str); 2] = [
        ("confluence_delete", "/wiki/api/v2/pages/12345", "Page"),
        (
            "confluence_blog_delete",
            "/wiki/api/v2/blogposts/12345",
            "Blog post",
        ),
    ];

    fn purge_arguments() -> Value {
        json!({"id": "12345", "purge": true, "confirm": true})
    }

    /// What a delete reads and plans from: content that is current.
    fn current_content() -> Value {
        json!({"id": "12345", "title": "t", "status": "current"})
    }

    /// The query of each `DELETE` `site` has had.
    async fn delete_queries(site: &MockServer) -> Vec<Option<String>> {
        site.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.query().map(str::to_string))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delete_with_purge_cancelled_while_trashing_does_not_purge() {
        let guard = EnvGuard::take();
        for (tool, endpoint, what) in CONTENT_DELETES {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount(&site, "GET", endpoint, current_content(), Duration::ZERO).await;
            mount_held_after(&site, "DELETE", endpoint, 0, ResponseTemplate::new(204)).await;

            // The read, then the move to the trash.
            let error = cancel_while_writing(&site, tool, purge_arguments(), endpoint, 2).await;

            let expected = format!("{what} 12345 was moved to the trash and not purged");
            assert!(error.contains(&expected), "{tool}: {error}");
            assert_eq!(delete_queries(&site).await, [None], "{tool}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delete_with_purge_cancelled_while_reading_deletes_nothing() {
        let guard = EnvGuard::take();
        for (tool, endpoint, _) in CONTENT_DELETES {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            let read = ResponseTemplate::new(200).set_body_json(current_content());
            mount_held_after(&site, "GET", endpoint, 0, read).await;

            let error = cancel_while_writing(&site, tool, purge_arguments(), endpoint, 1).await;

            assert!(
                error.contains("cancelled before anything was submitted"),
                "{tool}: {error}"
            );
            assert!(delete_queries(&site).await.is_empty(), "{tool}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delete_with_purge_cancelled_while_purging_records_the_delete() {
        let guard = EnvGuard::take();
        for (tool, endpoint, what) in CONTENT_DELETES {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount(&site, "GET", endpoint, current_content(), Duration::ZERO).await;
            mount_held_after(&site, "DELETE", endpoint, 1, ResponseTemplate::new(204)).await;

            let error = cancel_while_writing(&site, tool, purge_arguments(), endpoint, 3).await;

            let expected = format!(
                "Moved {} 12345 to the trash, then purged it",
                what.to_lowercase()
            );
            assert!(error.contains(&expected), "{tool}: {error}");
        }
    }

    /// rust-works/jiraiya#661: content already in the trash, and a draft, are
    /// deleted permanently with one request, which a call cancelled while it
    /// reads the item does not send.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_permanent_delete_cancelled_while_reading_sends_nothing() {
        let guard = EnvGuard::take();
        for (flag, status, outcome) in [
            (
                "purge",
                "trashed",
                "was not purged and is still in the trash",
            ),
            ("draft", "draft", "was not discarded and is still a draft"),
        ] {
            for (tool, endpoint, what) in CONTENT_DELETES {
                let site = MockServer::start().await;
                let _home = guard.set_credentials(&site.uri());
                let content = json!({"id": "12345", "title": "t", "status": status});
                let read = ResponseTemplate::new(200).set_body_json(content);
                mount_held_after(&site, "GET", endpoint, 0, read).await;

                let arguments = json!({"id": "12345", flag: true, "confirm": true});
                let error = cancel_while_writing(&site, tool, arguments, endpoint, 1).await;

                let expected =
                    format!("cancelled before anything was submitted: {what} 12345 {outcome}");
                assert!(error.contains(&expected), "{tool}: {error}");
                assert!(delete_queries(&site).await.is_empty(), "{tool}");
            }
        }
    }

    /// rust-works/jiraiya#661: a comment has no trash, so a delete cancelled
    /// while it reads the comment does not delete it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_comment_delete_cancelled_while_reading_deletes_nothing() {
        let guard = EnvGuard::take();
        let site = MockServer::start().await;
        let _home = guard.set_credentials(&site.uri());
        let endpoint = "/wiki/api/v2/footer-comments/5";
        let read = ResponseTemplate::new(200).set_body_json(json!({"id": "5", "pageId": "456"}));
        mount_held_after(&site, "GET", endpoint, 0, read).await;
        let replies = "/wiki/api/v2/footer-comments/5/children";
        mount(
            &site,
            "GET",
            replies,
            json!({"results": []}),
            Duration::ZERO,
        )
        .await;

        let arguments = json!({"comment_id": "5", "kind": "footer", "confirm": true});
        let error =
            cancel_while_writing(&site, "confluence_comment_delete", arguments, endpoint, 1).await;

        assert!(
            error.contains(
                "cancelled before anything was submitted: Footer comment 5 on page 456 was not \
                 deleted"
            ),
            "{error}"
        );
        assert!(delete_queries(&site).await.is_empty());
    }

    /// Either request of the two, rate limited and cancelled, is not sent
    /// again, and the record says where that left the page.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_rate_limited_delete_with_purge_is_not_sent_again() {
        let guard = EnvGuard::take();
        let (tool, endpoint, _) = CONTENT_DELETES[0];
        for (trashed, queries) in [
            (0, vec![None]),
            (1, vec![None, Some("purge=true".to_string())]),
        ] {
            let site = MockServer::start().await;
            let _home = guard.set_credentials(&site.uri());
            mount(&site, "GET", endpoint, current_content(), Duration::ZERO).await;
            mount_limited_after(
                &site,
                "DELETE",
                endpoint,
                trashed,
                ResponseTemplate::new(204),
            )
            .await;

            let count = 1 + queries.len();
            let error = cancel_while_writing(&site, tool, purge_arguments(), endpoint, count).await;

            assert!(error.contains(NOT_SENT_AGAIN), "{error}");
            assert_eq!(
                error.contains("Page 12345 was moved to the trash but not purged"),
                trashed == 1,
                "{error}"
            );
            assert_eq!(delete_queries(&site).await, queries);
        }
    }
}
