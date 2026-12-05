//! MCP tool handlers that change every page or blog post a CQL query matches
//! (rust-works/jiraiya#469).
//!
//! The tools are `confluence_bulk_label_add`, `confluence_bulk_label_remove`,
//! `confluence_bulk_move`, `confluence_bulk_delete`,
//! `confluence_bulk_restrict`, `confluence_bulk_watch` and
//! `confluence_bulk_unwatch`, the counterparts of `jiraiya confluence bulk`.
//! The engine is [`crate::atlassian::confluence_api`]'s bulk module.
//!
//! Every call that changes anything needs `expected_count`, the number the dry
//! run counted, so that a query that has come to match more cannot act. The
//! writes also need `confirm: true`, as the Jira bulk tools do; watch and
//! unwatch, which change only the caller's own watch, do not.

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, shorten_reason};
use crate::atlassian::confluence_api::{BulkChange, BulkReport, ConfluenceApi, BULK_MCP};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `confluence_bulk_label_add` and
/// `confluence_bulk_label_remove` tools.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBulkLabelParams {
    /// CQL query choosing the pages and blog posts (e.g. `type = page AND
    /// space = "ENG" AND label = "stale"`). It may match at most 500 results,
    /// and nothing but pages and blog posts.
    pub cql: String,
    /// Labels to add or remove.
    pub labels: Vec<String>,
    /// The `matched` count the dry run returned. Required unless `dry_run`:
    /// the call changes nothing when the query matches another number.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// List every match instead of changing anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to change the labels (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `confluence_bulk_move` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBulkMoveParams {
    /// CQL query choosing the pages to move. It may match at most 500
    /// results, and nothing but pages.
    pub cql: String,
    /// ID of the page or folder to move them under.
    pub target_id: String,
    /// Allow matches in another space than the target's, which move there with
    /// everything under them. Defaults to `false`, which refuses the run.
    #[serde(default)]
    pub allow_cross_space: bool,
    /// The `matched` count the dry run returned. Required unless `dry_run`:
    /// the call moves nothing when the query matches another number.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// List every match and what would move instead of moving anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to move the pages (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `confluence_bulk_delete` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBulkDeleteParams {
    /// CQL query choosing the pages and blog posts to move to the trash. It
    /// may match at most 500 results, and nothing but pages and blog posts.
    pub cql: String,
    /// The `matched` count the dry run returned. Required unless `dry_run`:
    /// the call deletes nothing when the query matches another number.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// List every match instead of deleting anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to move them to the trash (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `confluence_bulk_restrict` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBulkRestrictParams {
    /// CQL query choosing the pages and blog posts to restrict. It may match
    /// at most 500 results, and nothing but pages and blog posts.
    pub cql: String,
    /// `read` restricts viewing, `update` editing.
    pub operation: String,
    /// Account ID of the user to grant it to. Give this or `group`.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Name or ID of the group to grant it to. Give this or `account_id`.
    #[serde(default)]
    pub group: Option<String>,
    /// The `matched` count the dry run returned. Required unless `dry_run`:
    /// the call restricts nothing when the query matches another number.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// List every match and what it would be granted instead of granting
    /// anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to restrict them (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `confluence_bulk_watch` and `confluence_bulk_unwatch`
/// tools.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBulkWatchParams {
    /// CQL query choosing the pages and blog posts. It may match at most 500
    /// results, and nothing but pages and blog posts.
    pub cql: String,
    /// The `matched` count the dry run returned. Required unless `dry_run`:
    /// the call changes nothing when the query matches another number.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// List every match instead of changing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// One bulk call: the query, the change and the guards.
pub(crate) struct BulkCall {
    cql: String,
    change: BulkChange,
    expected_count: Option<usize>,
    dry_run: bool,
}

/// Refuses a call without `confirm: true`, where one is asked for (`confirm`
/// is `None` where not), unless it is a dry run.
fn require_confirm(what: &str, confirm: Option<bool>, dry_run: bool) -> Result<()> {
    if dry_run || confirm != Some(false) {
        return Ok(());
    }
    bail!(
        "Refusing to {what}: pass `confirm: true` to authorise this bulk change, or \
         `dry_run: true` to preview it."
    )
}

impl BulkCall {
    /// A call that changes something, checked before any request is sent:
    /// without `confirm` where it is asked for, or without `expected_count`,
    /// only a dry run goes on.
    pub(crate) fn new(
        cql: String,
        change: BulkChange,
        expected_count: Option<usize>,
        dry_run: bool,
        confirm: Option<bool>,
    ) -> Result<Self> {
        let what = format!("{} in bulk", change.verb());
        require_confirm(&what, confirm, dry_run)?;
        if !dry_run && expected_count.is_none() {
            bail!(
                "Refusing to {what} without `expected_count`: run the call with `dry_run: true` \
                 first and pass the `matched` count it returns, so a query that matches more \
                 than was meant changes nothing."
            );
        }
        Ok(Self {
            cql,
            change,
            expected_count,
            dry_run,
        })
    }
}

impl ConfluenceBulkLabelParams {
    /// The call adding the labels, or with `remove` removing them.
    pub(crate) fn call(self, remove: bool) -> Result<BulkCall> {
        let change = if remove {
            BulkChange::RemoveLabels(self.labels)
        } else {
            BulkChange::AddLabels(self.labels)
        };
        BulkCall::new(
            self.cql,
            change,
            self.expected_count,
            self.dry_run,
            Some(self.confirm),
        )
    }
}

impl ConfluenceBulkMoveParams {
    pub(crate) fn call(self) -> Result<BulkCall> {
        let change = BulkChange::Move {
            target: self.target_id,
            allow_cross_space: self.allow_cross_space,
        };
        BulkCall::new(
            self.cql,
            change,
            self.expected_count,
            self.dry_run,
            Some(self.confirm),
        )
    }
}

impl ConfluenceBulkDeleteParams {
    pub(crate) fn call(self) -> Result<BulkCall> {
        BulkCall::new(
            self.cql,
            BulkChange::Delete,
            self.expected_count,
            self.dry_run,
            Some(self.confirm),
        )
    }
}

impl ConfluenceBulkRestrictParams {
    pub(crate) fn call(self) -> Result<BulkCall> {
        let change = BulkChange::Restrict {
            operation: self.operation,
            account_id: self.account_id,
            group: self.group,
        };
        BulkCall::new(
            self.cql,
            change,
            self.expected_count,
            self.dry_run,
            Some(self.confirm),
        )
    }
}

impl ConfluenceBulkWatchParams {
    /// The call watching what the query matches, or with `unwatch` removing
    /// the watch.
    pub(crate) fn call(self, unwatch: bool) -> Result<BulkCall> {
        let change = if unwatch {
            BulkChange::Unwatch
        } else {
            BulkChange::Watch
        };
        BulkCall::new(self.cql, change, self.expected_count, self.dry_run, None)
    }
}

/// What the request log says a run did, should the call be cancelled.
fn progress(report: &BulkReport) -> String {
    let ids = &report.ids;
    let listed = |ids: &[String]| {
        if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        }
    };
    format!(
        "Bulk {} of {} matched. Changed: {}. Failed: {}. Not tried: {}",
        report.operation,
        report.matched,
        listed(&ids.changed),
        listed(&ids.failed),
        listed(&ids.not_tried)
    )
}

/// Plans the call and, unless it is a dry run, carries it out; returns the
/// report as YAML.
pub(crate) async fn bulk_yaml(api: &ConfluenceApi, call: BulkCall) -> Result<String> {
    let task = TaskCall::current();
    // Planning only reads, so a cancel there drops it and changes nothing.
    // Boxed, to keep the future its callers hold small.
    let plan = task
        .read_before_submitting(Box::pin(api.plan_bulk(&call.cql, call.change, BULK_MCP)))
        .await?;
    let mut report = match call.expected_count {
        Some(expected) if !call.dry_run => {
            task.check_not_cancelled()?;
            let report = Box::pin(api.apply_bulk(&plan, expected, BULK_MCP)).await?;
            task.record(progress(&report));
            report
        }
        expected => {
            if let Some(expected) = expected {
                plan.expect_count(expected)?;
            }
            plan.preview()
        }
    };
    for result in &mut report.results {
        if let Some(detail) = &mut result.detail {
            shorten_reason(detail);
        }
    }
    serde_norway::to_string(&report).context("Failed to serialize the bulk report as YAML")
}

/// Runs a bulk call with the call's credentials and answers it: a dry run's
/// preview, capped as any answer is, or the report of what was done, of which
/// the cap cuts only the `results`. What comes before them names every match
/// by what happened to it, and stays small: a run takes at most 500.
async fn bulk_tool_result(call: Result<BulkCall>) -> Result<CallToolResult, McpError> {
    let call = call.map_err(tool_error)?;
    let dry_run = call.dry_run;
    let yaml = (async {
        let (client, _) = create_client()?;
        bulk_yaml(&ConfluenceApi::new(client), call).await
    })
    .await
    .map_err(tool_error_or_cancelled)?;
    Ok(if dry_run {
        build_truncated_result(yaml)
    } else {
        let record = record_of(&yaml);
        build_record_result(yaml, record)
    })
}

/// The part of a report of a change that the cap leaves whole: all of it down
/// to its `results`.
fn record_of(yaml: &str) -> std::ops::Range<usize> {
    0..yaml.find("\nresults:").map_or(yaml.len(), |at| at + 1)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_bulk_tool_router` fn.
#[tool_router(router = confluence_bulk_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: add labels to everything a CQL query matches.
    #[tool(
        description = "Add labels to every Confluence page and blog post a CQL query matches \
                       (at most 500; a query matching anything else is refused). First call \
                       with `dry_run: true`, which lists every match and returns `matched`; \
                       the change then needs `confirm: true` and `expected_count` set to it, \
                       and changes nothing when the query matches another number. Pages are \
                       changed one at a time; a failure does not stop the rest. Returns YAML \
                       {operation, cql, dry_run, matched, failure, ids, notes, results}: check \
                       `failure` and `ids.failed`. Confluence Cloud only. Mirrors `jiraiya \
                       confluence bulk label add`.",
        annotations(
            title = "Bulk-add Confluence labels",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_label_add(
        &self,
        Parameters(params): Parameters<ConfluenceBulkLabelParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call(false)).await
    }

    /// Tool: remove labels from everything a CQL query matches.
    #[tool(
        description = "Remove labels from every Confluence page and blog post a CQL query \
                       matches (at most 500; a query matching anything else is refused). Only \
                       the labels each has are removed. First call with `dry_run: true`, \
                       which lists every match and returns `matched`; the change then needs \
                       `confirm: true` and `expected_count` set to it. Returns the YAML \
                       `confluence_bulk_label_add` does. Confluence Cloud only. Mirrors \
                       `jiraiya confluence bulk label remove`.",
        annotations(
            title = "Bulk-remove Confluence labels",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_label_remove(
        &self,
        Parameters(params): Parameters<ConfluenceBulkLabelParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call(true)).await
    }

    /// Tool: move every page a CQL query matches under one parent.
    #[tool(
        description = "Move every Confluence page a CQL query matches (at most 500, pages \
                       only) under the page or folder `target_id`, in the query's order, each \
                       with everything under it. A matched page under another matched page \
                       goes with that one; one already directly under the target stays. \
                       Refused whole when the query matches the target or a page above it, or \
                       a page in another space without `allow_cross_space: true`. First call \
                       with `dry_run: true`, which lists every match and returns `matched`; \
                       the move then needs `confirm: true` and `expected_count` set to it. \
                       Returns the YAML `confluence_bulk_label_add` does. Confluence Cloud \
                       only. Mirrors `jiraiya confluence bulk move`.",
        annotations(
            title = "Bulk-move Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_move(
        &self,
        Parameters(params): Parameters<ConfluenceBulkMoveParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call()).await
    }

    /// Tool: move everything a CQL query matches to the trash.
    #[tool(
        description = "Move every Confluence page and blog post a CQL query matches (at most \
                       500; a query matching anything else is refused) to the trash. Nothing \
                       is purged. Pages and folders under a deleted page that the query does \
                       not match are not deleted: they move up to its parent. First call with \
                       `dry_run: true`, which lists every match and returns `matched`; show \
                       the user that list. The delete then needs `confirm: true` and \
                       `expected_count` set to it, and deletes nothing when the query matches \
                       another number. Returns the YAML `confluence_bulk_label_add` does. \
                       Confluence Cloud only. Mirrors `jiraiya confluence bulk delete`.",
        annotations(
            title = "Bulk-delete Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_delete(
        &self,
        Parameters(params): Parameters<ConfluenceBulkDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call()).await
    }

    /// Tool: restrict everything a CQL query matches.
    #[tool(
        description = "Grant one user (`account_id`) or group (`group`) the `read` or \
                       `update` restriction on every Confluence page and blog post a CQL \
                       query matches (at most 500; a query matching anything else is \
                       refused). A restriction locks others out. Where the operation has no \
                       user or group yet and the one named is not the caller, the caller is \
                       granted it first, so as not to be shut out; and since whoever a view \
                       restriction names can edit only if an edit restriction names them too, \
                       the first `read` restriction on content not restricted for editing \
                       grants the caller `update` as well. A grant that fails after one to the \
                       caller stops the run. First call with `dry_run: true`, \
                       which lists every match, says where that happens, and returns \
                       `matched`; the change then needs `confirm: true` and `expected_count` \
                       set to it. Returns the YAML `confluence_bulk_label_add` does. \
                       Confluence Cloud only, and a plan with page restrictions. Mirrors \
                       `jiraiya confluence bulk restrict`.",
        annotations(
            title = "Bulk-restrict Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_restrict(
        &self,
        Parameters(params): Parameters<ConfluenceBulkRestrictParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call()).await
    }

    /// Tool: watch everything a CQL query matches.
    #[tool(
        description = "Watch every Confluence page and blog post a CQL query matches (at most \
                       500; a query matching anything else is refused): the caller becomes a \
                       watcher of each. Needs no `confirm`, but `expected_count`: first call \
                       with `dry_run: true`, which lists every match and returns `matched`. \
                       Returns the YAML `confluence_bulk_label_add` does. Confluence Cloud \
                       only. Mirrors `jiraiya confluence bulk watch`.",
        annotations(
            title = "Bulk-watch Confluence pages",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_watch(
        &self,
        Parameters(params): Parameters<ConfluenceBulkWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call(false)).await
    }

    /// Tool: stop watching everything a CQL query matches.
    #[tool(
        description = "Stop watching every Confluence page and blog post a CQL query matches \
                       (at most 500; a query matching anything else is refused): the caller \
                       is removed as a watcher of each. Needs no `confirm`, but \
                       `expected_count`: first call with `dry_run: true`, which lists every \
                       match and returns `matched`. Returns the YAML \
                       `confluence_bulk_label_add` does. Confluence Cloud only. Mirrors \
                       `jiraiya confluence bulk unwatch`.",
        annotations(
            title = "Bulk-unwatch Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_bulk_unwatch(
        &self,
        Parameters(params): Parameters<ConfluenceBulkWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        bulk_tool_result(params.call(true)).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use rmcp::model::CallToolResult;
    use serde_json::{json, Value};
    use wiremock::{MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::confluence_api::bulk_test_site::*;
    use crate::atlassian::interrupt::test_support::cancelled;
    use crate::mcp::cancel::with_task_call;
    use crate::mcp::truncate::capping;

    fn params<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    fn refusal<T>(result: Result<T>) -> String {
        match result {
            Ok(_) => panic!("accepted"),
            Err(error) => error.to_string(),
        }
    }

    async fn yaml(server: &MockServer, call: Result<BulkCall>) -> Value {
        let yaml = bulk_yaml(&api(server), call.unwrap()).await.unwrap();
        serde_norway::from_str(&yaml).unwrap()
    }

    #[test]
    fn a_change_needs_confirm_and_the_expected_count() {
        let delete = |value: Value| params::<ConfluenceBulkDeleteParams>(value).call();
        assert!(refusal(delete(json!({"cql": "x"}))).contains("pass `confirm: true`"));
        assert!(refusal(delete(json!({"cql": "x", "expected_count": 1})))
            .contains("pass `confirm: true`"));
        assert!(refusal(delete(json!({"cql": "x", "confirm": true})))
            .contains("without `expected_count`"));
        assert!(delete(json!({"cql": "x", "dry_run": true})).is_ok());
        assert!(delete(json!({"cql": "x", "confirm": true, "expected_count": 1})).is_ok());
    }

    #[test]
    fn every_change_asks_for_the_expected_count() {
        let labels = json!({"cql": "x", "labels": ["a"], "confirm": true});
        for remove in [false, true] {
            let call = params::<ConfluenceBulkLabelParams>(labels.clone()).call(remove);
            assert!(refusal(call).contains("without `expected_count`"));
        }
        let call = params::<ConfluenceBulkMoveParams>(
            json!({"cql": "x", "target_id": "9", "confirm": true}),
        )
        .call();
        assert!(refusal(call).contains("move in bulk without `expected_count`"));
        let call = params::<ConfluenceBulkRestrictParams>(
            json!({"cql": "x", "operation": "read", "group": "g", "confirm": true}),
        )
        .call();
        assert!(refusal(call).contains("restrict in bulk without `expected_count`"));
        // Watching needs no `confirm`, and still the count.
        for unwatch in [false, true] {
            let call = params::<ConfluenceBulkWatchParams>(json!({"cql": "x"})).call(unwatch);
            assert!(refusal(call).contains("without `expected_count`"));
            let call =
                params::<ConfluenceBulkWatchParams>(json!({"cql": "x", "expected_count": 2}))
                    .call(unwatch);
            assert!(call.is_ok());
        }
    }

    #[tokio::test]
    async fn a_dry_run_lists_every_match_and_changes_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        let call =
            params::<ConfluenceBulkDeleteParams>(json!({"cql": "x", "dry_run": true})).call();
        let report = yaml(&server, call).await;
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["matched"], 2);
        assert_eq!(report["ids"]["would_change"], json!(["1", "2"]));
        assert_eq!(report["results"][1]["title"], "T2");
        assert!(writes(&server).await.is_empty());
        // A count given with a dry run is held to as well.
        let call = params::<ConfluenceBulkDeleteParams>(
            json!({"cql": "x", "dry_run": true, "expected_count": 3}),
        )
        .call();
        let error = refusal(bulk_yaml(&api(&server), call.unwrap()).await);
        assert!(error.contains("not the 3 expected"), "{error}");
    }

    #[tokio::test]
    async fn a_change_with_another_count_changes_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        let call = params::<ConfluenceBulkWatchParams>(json!({"cql": "x", "expected_count": 1}))
            .call(false);
        let error = refusal(bulk_yaml(&api(&server), call.unwrap()).await);
        assert!(error.contains("not the 1 expected"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_change_reports_each_match_and_keeps_the_ids_whole() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount(&server, "POST", "/wiki/rest/api/user/watch/content/1", 204).await;
        let long = "x".repeat(5000);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/2",
            ))
            .respond_with(ResponseTemplate::new(403).set_body_string(long))
            .mount(&server)
            .await;
        let call = params::<ConfluenceBulkWatchParams>(json!({"cql": "x", "expected_count": 2}))
            .call(false)
            .unwrap();
        let text_yaml = bulk_yaml(&api(&server), call).await.unwrap();
        let report: Value = serde_norway::from_str(&text_yaml).unwrap();
        assert_eq!(report["ids"]["changed"], json!(["1"]));
        assert_eq!(report["ids"]["failed"], json!(["2"]));
        assert_eq!(
            report["failure"],
            "Bulk watch did not complete: of 2 matched, 1 failed"
        );
        // The reason is shortened.
        assert!(report["results"][1]["detail"].as_str().unwrap().len() < 2100);

        let _cap = capping::cap_responses_at(10);
        let record = record_of(&text_yaml);
        let cut = text(&build_record_result(text_yaml, record));
        assert!(
            cut.contains("failed:\n  - '2'") || cut.contains("failed:\n- '2'"),
            "{cut}"
        );
        assert!(!cut.contains("results:\n"), "{cut}");
    }

    #[tokio::test]
    async fn a_call_cancelled_while_planning_changes_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        let call = params::<ConfluenceBulkWatchParams>(json!({"cql": "x", "expected_count": 1}))
            .call(false)
            .unwrap();
        let error = with_task_call(
            TaskCall::with_token(cancelled()),
            bulk_yaml(&api(&server), call),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("before anything was submitted"));
        assert!(writes(&server).await.is_empty());
    }

    #[test]
    fn the_request_log_is_told_what_was_done() {
        let report = BulkReport {
            operation: "watch",
            cql: "x".to_string(),
            dry_run: false,
            matched: 2,
            failure: None,
            ids: crate::atlassian::confluence_api::BulkIds {
                changed: vec!["1".to_string(), "2".to_string()],
                ..Default::default()
            },
            notes: Vec::new(),
            results: Vec::new(),
        };
        assert_eq!(
            progress(&report),
            "Bulk watch of 2 matched. Changed: 1, 2. Failed: none. Not tried: none"
        );
    }

    /// Each tool runs its change with the call's credentials, and refuses one
    /// without its guards before any request.
    #[tokio::test]
    async fn the_tools_guard_and_then_run() {
        let site = MockServer::start().await;
        mount_pages(&site, &["1"]).await;
        mount_get(&site, "/wiki/api/v2/pages/1/labels", json!({"results": []})).await;
        let env = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = env.set_credentials(&site.uri());
        let server = JiraiyaServer::new();
        let preview = json!({"cql": "x", "dry_run": true, "labels": ["a"]});
        for result in [
            server
                .confluence_bulk_label_add(Parameters(params(preview.clone())))
                .await,
            server
                .confluence_bulk_label_remove(Parameters(params(preview)))
                .await,
            server
                .confluence_bulk_delete(Parameters(params(json!({"cql": "x", "dry_run": true}))))
                .await,
            server
                .confluence_bulk_watch(Parameters(params(json!({"cql": "x", "dry_run": true}))))
                .await,
            server
                .confluence_bulk_unwatch(Parameters(params(json!({"cql": "x", "dry_run": true}))))
                .await,
        ] {
            assert!(text(&result.unwrap()).contains("matched: 1"));
        }
        for result in [
            server
                .confluence_bulk_move(Parameters(params(json!({"cql": "x", "target_id": "9"}))))
                .await,
            server
                .confluence_bulk_restrict(Parameters(params(
                    json!({"cql": "x", "operation": "read", "group": "g"}),
                )))
                .await,
        ] {
            assert!(result.unwrap_err().message.contains("confirm: true"));
        }
        assert!(writes(&site).await.is_empty());
        mount(&site, "POST", "/wiki/rest/api/user/watch/content/1", 204).await;
        let result = server
            .confluence_bulk_watch(Parameters(params(json!({"cql": "x", "expected_count": 1}))))
            .await
            .unwrap();
        assert!(text(&result).contains("changed:"));
    }
}
