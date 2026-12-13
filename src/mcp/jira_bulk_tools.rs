//! MCP tool handlers for Jira bulk operations.
//!
//! The tools are `jira_move`, `jira_bulk_transition`,
//! `jira_bulk_transition_list`, `jira_bulk_edit`, `jira_bulk_fields`,
//! `jira_bulk_delete`, `jira_bulk_watch`, `jira_bulk_unwatch` and
//! `jira_bulk_status`.
//!
//! Each handler builds a client and delegates to a `*_yaml` helper, which
//! tests drive against a `wiremock` server. The engine is
//! [`crate::atlassian::jira_bulk`]; the CLI counterparts are `jiraiya jira
//! move` and `jiraiya jira bulk`.
//!
//! The writes change up to 1,000 issues at once, so like the deleting tools
//! they refuse to run without `confirm: true`, unless `dry_run` is set. Watch
//! and unwatch are the exception: they change only the caller's own watch,
//! send no notification and can be undone, so they take no `confirm`.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::dry_run::dry_run_request_yaml;
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result};
use crate::atlassian::adf_validated::{check_value_schema, fill_value_local_ids};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk::{
    check_move_parent, delete_request_body, derive_edit_actions, describe_delete, describe_keys,
    edit_request_body, ensure_every_issue_grouped, issue_count, move_request_body,
    plan_bulk_transition, resolve_issue_selection, resolve_issue_type, subtask_count,
    transition_request_body, wait_for_bulk_task, watch_request_body, BulkOperation,
    BulkTaskProgress, WAIT_INTERVAL,
};
use crate::atlassian::jira_bulk_edit::{field_edits_from_maps, resolve_field_edits, FieldEditOp};
use crate::atlassian::jira_bulk_move::{resolve_move_mappings, status_pair};
use crate::atlassian::jira_marks::check_documents;
use crate::atlassian::jira_move_subtasks::{plan_move_subtasks, MoveDestination, SubtaskChoices};
use crate::atlassian::jira_named_ids::{check_bulk_held_versions, check_bulk_ids};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::comment_audience::check_bulk_comment;
use crate::cli::atlassian::jira::visibility::Caller;

/// How a write waits for its task, and the tool call it belongs to.
#[derive(Clone, Default)]
pub(crate) struct Wait {
    /// The poll interval and timeout; `None` returns at once.
    poll: Option<(Duration, Duration)>,
    /// The call's cancellation, which stops the wait, and its progress token,
    /// which hears the task's ID before the wait (rust-works/jiraiya#417).
    call: TaskCall,
}

/// How long a tool waits for its task: shorter than the CLI's ten minutes,
/// since an MCP client gives up on a slow call and would lose the task ID.
const MCP_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The wait a tool's `wait` flag asks for, in the tool call in progress.
fn wait_policy(wait: bool) -> Wait {
    Wait {
        poll: wait.then_some((WAIT_INTERVAL, MCP_WAIT_TIMEOUT)),
        call: TaskCall::current(),
    }
}

/// Refuses a write without `confirm: true`, unless it is a dry run.
fn require_confirm(what: &str, confirm: bool, dry_run: bool) -> Result<()> {
    if confirm || dry_run {
        return Ok(());
    }
    bail!(
        "Refusing to {what}: pass `confirm: true` to authorise this bulk change, or \
         `dry_run: true` to preview it."
    )
}

/// The result of a submitted bulk write.
#[derive(Debug, Serialize)]
struct SubmittedReport {
    /// `move`, `transition`, `edit`, `delete`, `watch` or `unwatch`.
    operation: &'static str,
    /// How many issues the request named; for a delete, the selected issues
    /// and the sub-tasks that go with them.
    issue_count: usize,
    /// How many of those are sub-tasks of the selected issues (delete only),
    /// as found when the call was made: Jira deletes any added after that
    /// too. Jira's own count, `progress.total_issue_count`, leaves them out.
    #[serde(skip_serializing_if = "Option::is_none")]
    subtask_count: Option<usize>,
    /// The task ID, for `jira_bulk_status`.
    task_id: String,
    /// Why the task did not succeed on every issue, or why waiting for it
    /// failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    /// The finished task, when `wait` was set and it finished. Last, so that
    /// the response cap, which cuts a submit's answer only from the task's
    /// `failed_issues` on, keeps the rest of the report.
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<BulkTaskProgress>,
}

/// Previews (for `dry_run`) or submits `body`, waiting for the task when asked.
/// `subtask_count` is set only for a delete, whose `issue_count` includes them.
///
/// Whatever is read to build `body` goes under
/// [`TaskCall::read_before_submitting`], so that a cancelled call stops
/// reading.
async fn submit_yaml(
    client: &AtlassianClient,
    operation: BulkOperation,
    body: serde_json::Value,
    issue_count: usize,
    subtask_count: Option<usize>,
    dry_run: bool,
    wait: Wait,
) -> Result<String> {
    if dry_run {
        return dry_run_request_yaml("POST", operation.path().to_string(), Some(body));
    }
    wait.call.check_not_cancelled()?;
    let task = client.submit_bulk_operation(operation, &body).await?;
    // Once submitted, the task ID must reach the caller whatever happens while
    // waiting, or a retry would apply the change twice.
    let (progress, failure) = match wait.poll {
        Some((interval, timeout)) => {
            wait.call
                .announce(format!(
                    "Jira bulk {} task {} submitted; waiting for it. Cancelling stops the \
                     wait, not the task: `jira_bulk_status` reads it.",
                    operation.noun(),
                    task.task_id
                ))
                .await;
            let waited = wait_for_bulk_task(client, &task.task_id, interval, timeout);
            match wait.call.unless_cancelled(waited).await {
                Some(Ok(progress)) => {
                    let failure = progress.failure();
                    (Some(progress), failure)
                }
                Some(Err(e)) => (
                    None,
                    Some(format!(
                        "The task was submitted, but waiting for it failed: {e:#}"
                    )),
                ),
                None => {
                    let failure =
                        wait.call
                            .stopped_waiting("Jira", "jira_bulk_status", &task.task_id);
                    (None, Some(failure))
                }
            }
        }
        None => (None, None),
    };
    let report = SubmittedReport {
        operation: operation.noun(),
        issue_count,
        subtask_count,
        task_id: task.task_id,
        failure,
        progress,
    };
    serde_norway::to_string(&report).context("Failed to serialize the bulk result as YAML")
}

// ── parameters ─────────────────────────────────────────────────────────────

/// Parameters for the `jira_move` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MoveParams {
    /// Issue keys to move (at most 1,000). Give `keys` or `jql`, not both.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`; it must match 1 to
    /// 1,000 issues.
    #[serde(default)]
    pub jql: Option<String>,
    /// Destination project key.
    pub project: String,
    /// Destination issue type, by name (any case) or ID.
    pub issue_type: String,
    /// Destination parent issue key or ID. Required for a subtask type. The
    /// dry run refuses a parent Jira would: one of the issues moved, one that
    /// is not a level above the type, or, for a subtask, one in another
    /// project.
    #[serde(default)]
    pub parent: Option<String>,
    /// Status mappings: a status the issues are in and the destination
    /// workflow lacks (Jira keeps a status it has) to one of the destination
    /// workflow's, each a name (any case) or ID, e.g. `{"In Review": "In
    /// Progress"}`. With any mapping Jira stops sending statuses the
    /// destination lacks to its initial status, so map each such status.
    /// It does not reach subtasks that move with the issues: see
    /// `subtask_status_map`.
    #[serde(default)]
    pub status_map: BTreeMap<String, String>,
    /// Values for fields the destination requires, keyed by field name (any
    /// case) or ID on its create screen. Each value is text: JFM for a
    /// rich-text field, comma-separated values for a list field. Select
    /// options, versions, components and other values the screen lists are
    /// named (any case) or given by ID, and sent as IDs; other values as
    /// written. A field the destination does not require is refused, since
    /// Jira ignores it. Issues that have a value keep it. With any field Jira
    /// stops inferring required values, so give one for each required field
    /// some issue leaves empty. They do not reach subtasks that move with the
    /// issues: see `subtask_fields`.
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    /// The type the subtasks that move to the destination project with the
    /// issues take there, by name (any case) or ID: one of its subtask types.
    /// Without it, and without `subtask_status_map` or `subtask_fields`, Jira
    /// picks one. Not with an `issue_type` above a task, such as an epic; with
    /// a subtask `issue_type` the subtasks go under `parent` beside the
    /// issues.
    #[serde(default)]
    pub subtask_type: Option<String>,
    /// Status mappings for the subtasks that move to the destination project
    /// with the issues, written as `status_map`, to statuses of their type's
    /// workflow there. With any, map every status that workflow lacks among
    /// them. Without, such a subtask goes to the initial status; with a
    /// subtask `issue_type` and no `subtask_*` option Jira refuses the move
    /// instead. Where the destination has more than one subtask type, name
    /// theirs in `subtask_type`.
    #[serde(default)]
    pub subtask_status_map: BTreeMap<String, String>,
    /// Values for fields the subtasks' type in the destination requires, for
    /// the subtasks that move there with the issues, keyed and written as
    /// `fields`. Subtasks that have a value keep it. With any, Jira stops
    /// inferring required values for them, so give one for each required field
    /// some subtask leaves empty. Where the destination has more than one
    /// subtask type, name theirs in `subtask_type`.
    #[serde(default)]
    pub subtask_fields: BTreeMap<String, String>,
    /// Whether Jira emails a bulk change notification. Defaults to `true`.
    #[serde(default)]
    pub send_notification: Option<bool>,
    /// Wait for the task to finish and include its result. Defaults to
    /// `false`, which returns the task ID for `jira_bulk_status`.
    #[serde(default)]
    pub wait: bool,
    /// Return the request that would be sent instead of sending it, with what
    /// happens to the sub-tasks of the selected issues.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to perform the move (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `jira_bulk_transition` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkTransitionParams {
    /// Issue keys to transition (at most 1,000). Give `keys` or `jql`.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`.
    #[serde(default)]
    pub jql: Option<String>,
    /// Transition name (any case) or ID, resolved in each workflow the issues
    /// use.
    pub transition: String,
    /// Whether Jira emails a bulk change notification. Defaults to `true`.
    #[serde(default)]
    pub send_notification: Option<bool>,
    /// Wait for the task to finish and include its result.
    #[serde(default)]
    pub wait: bool,
    /// Return the request that would be sent instead of sending it.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to perform the transition (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `jira_bulk_transition_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkTransitionListParams {
    /// Issue keys (at most 1,000). Give `keys` or `jql`.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`.
    #[serde(default)]
    pub jql: Option<String>,
}

/// Parameters for the `jira_bulk_fields` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkFieldsParams {
    /// Issue keys (at most 1,000). Give `keys` or `jql`.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`.
    #[serde(default)]
    pub jql: Option<String>,
    /// List just the fields whose name matches this text.
    #[serde(default)]
    pub search: Option<String>,
}

/// Parameters for the `jira_bulk_edit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkEditParams {
    /// Issue keys to edit (at most 1,000). Give `keys` or `jql`.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`.
    #[serde(default)]
    pub jql: Option<String>,
    /// Fields to set, by name (any case) or ID, each to a text value read by
    /// the field's type, e.g. `{"Labels": "a, b", "Priority": "High", "Due
    /// date": "2026-12-31"}`. List fields take comma-separated values or
    /// `[a, b]` and replace what the issues have; priorities, issue types,
    /// select options, components and versions are named or given by ID
    /// (components and versions from the issues' project);
    /// rich-text fields take JFM; user fields (the assignee, the reporter,
    /// user pickers) take account IDs, never display names. An empty value
    /// (or `[]`) clears a labels,
    /// components, versions, multi-select, number, date or user field (not
    /// the reporter). Use these (with `add_fields` and `remove_fields`) or
    /// `edits`.
    #[serde(default)]
    pub set_fields: BTreeMap<String, String>,
    /// Values to add to labels, components or versions fields, by field name
    /// or ID, e.g. `{"Labels": "triaged"}`.
    #[serde(default)]
    pub add_fields: BTreeMap<String, String>,
    /// Values to remove from labels, components or versions fields, by field
    /// name or ID.
    #[serde(default)]
    pub remove_fields: BTreeMap<String, String>,
    /// The API's `editedFieldsInput` object, instead of the `*_fields` maps,
    /// e.g. `{"labelsFields": [{"fieldId": "labels",
    /// "bulkEditMultiSelectFieldOption": "ADD", "labels": [{"name":
    /// "triaged"}]}]}` or `{"priority": {"priorityId": "2"}}`.
    /// `jira_bulk_fields` lists the field IDs and multi-value options.
    #[serde(default)]
    pub edits: Option<serde_json::Value>,
    /// Field IDs to edit (`selectedActions`), with `edits`. By default taken
    /// from `edits`.
    #[serde(default)]
    pub actions: Option<Vec<String>>,
    /// Whether Jira emails a bulk change notification. Defaults to `true`.
    #[serde(default)]
    pub send_notification: Option<bool>,
    /// Wait for the task to finish and include its result.
    #[serde(default)]
    pub wait: bool,
    /// Return the request that would be sent instead of sending it.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to perform the edit (not needed for `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `jira_bulk_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkDeleteParams {
    /// Issue keys to delete (at most 1,000). Give `keys` or `jql`, not both.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`; it must match 1 to
    /// 1,000 issues. Preview what it matches with `dry_run: true` first.
    #[serde(default)]
    pub jql: Option<String>,
    /// Whether Jira emails a bulk change notification. Defaults to `true`.
    #[serde(default)]
    pub send_notification: Option<bool>,
    /// Wait for the task to finish and include its result.
    #[serde(default)]
    pub wait: bool,
    /// The `issue_count` the dry run returned: the selected issues and their
    /// sub-tasks. The call refuses to delete when they now come to a different
    /// number. Required with `jql` (which runs again on this call), optional
    /// with `keys`.
    #[serde(default)]
    pub expected_issue_count: Option<usize>,
    /// Return how many issues the selection matched, how many sub-tasks go
    /// with them, and the request that would be sent, instead of deleting
    /// them.
    #[serde(default)]
    pub dry_run: bool,
    /// Must be `true` to delete the issues, permanently (not needed for
    /// `dry_run`).
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `jira_bulk_watch` and `jira_bulk_unwatch` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkWatchParams {
    /// Issue keys (at most 1,000). Give `keys` or `jql`, not both.
    #[serde(default)]
    pub keys: Vec<String>,
    /// JQL query selecting the issues instead of `keys`; it must match 1 to
    /// 1,000 issues.
    #[serde(default)]
    pub jql: Option<String>,
    /// Wait for the task to finish and include its result.
    #[serde(default)]
    pub wait: bool,
    /// Return how many issues the selection matched and the request that
    /// would be sent, instead of sending it.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_bulk_status` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BulkStatusParams {
    /// The task ID a bulk move, transition, edit, delete, watch or unwatch
    /// returned.
    pub task_id: String,
}

// ── helpers ────────────────────────────────────────────────────────────────

/// The `NAME=VALUE` pairs of a move's `fields` or `subtask_fields`.
fn move_fields(fields: &BTreeMap<String, String>) -> Vec<(String, serde_norway::Value)> {
    fields
        .iter()
        .map(|(name, text)| {
            let value = if text.is_empty() {
                serde_norway::Value::Null
            } else {
                serde_norway::Value::String(text.clone())
            };
            (name.trim().to_string(), value)
        })
        .collect()
}

pub(crate) async fn move_yaml(
    client: &AtlassianClient,
    params: &MoveParams,
    wait: Wait,
) -> Result<String> {
    require_confirm("move issues", params.confirm, params.dry_run)?;
    let status_map = params
        .status_map
        .iter()
        .map(|(from, to)| status_pair(from, to))
        .collect::<Result<Vec<_>>>()?;
    let subtask_status_map = params
        .subtask_status_map
        .iter()
        .map(|(from, to)| status_pair(from, to))
        .collect::<Result<Vec<_>>>()?;
    let fields = move_fields(&params.fields);
    let subtask_fields = move_fields(&params.subtask_fields);
    let choices = SubtaskChoices {
        issue_type: params.subtask_type.as_deref(),
        status_map: &subtask_status_map,
        fields: &subtask_fields,
    };
    let reads = async {
        let keys = resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
        let types = client.get_project_all_issue_types(&params.project).await?;
        let issue_type = resolve_issue_type(&params.project, &params.issue_type, &types)?;
        check_move_parent(issue_type, params.parent.as_deref())?;
        // Only the dry run tells of the sub-tasks, so a move looks them up
        // only for it, or to map them as chosen.
        let subtasks = if params.dry_run || !choices.is_empty() {
            let destination = MoveDestination {
                project: &params.project,
                issue_type,
                types: &types,
                parent: params.parent.as_deref(),
            };
            let tell = params.dry_run;
            Some(plan_move_subtasks(client, &keys, destination, choices, tell).await?)
        } else {
            None
        };
        // After the sub-tasks' plan, which refuses a selection or a parent that
        // no mapping would make good.
        let mut mappings = resolve_move_mappings(
            client,
            &keys,
            &params.project,
            issue_type,
            &status_map,
            &fields,
        )
        .await?;
        mappings.subtasks = subtasks.as_ref().and_then(|s| s.mapping.clone());
        let body = move_request_body(
            &keys,
            &params.project,
            &issue_type.id,
            params.parent.as_deref(),
            &mappings,
            params.send_notification.unwrap_or(true),
        )?;
        let preview = if let Some(subtasks) = subtasks.filter(|_| params.dry_run) {
            let under = params
                .parent
                .as_deref()
                .map(|p| format!(" under {p}"))
                .unwrap_or_default();
            let outcome = format!(
                "{} would be moved to {} as {}{under}.",
                subtasks.describe_moved(&issue_count(keys.len()), &keys),
                params.project,
                issue_type.name
            );
            Some((outcome, subtasks))
        } else {
            None
        };
        Ok((keys.len(), body, preview))
    };
    let (count, body, preview) = wait.call.read_before_submitting(reads).await?;
    if let Some((outcome, subtasks)) = preview {
        return selection_dry_run_yaml(&BulkSelectionDryRun {
            dry_run: true,
            outcome,
            issue_count: count,
            subtask_count: Some(subtasks.keys.len()),
            subtask_notes: subtasks.notes,
            method: "POST",
            path: BulkOperation::Move.path(),
            body,
        });
    }
    submit_yaml(
        client,
        BulkOperation::Move,
        body,
        count,
        None,
        params.dry_run,
        wait,
    )
    .await
}

pub(crate) async fn bulk_transition_yaml(
    client: &AtlassianClient,
    params: &BulkTransitionParams,
    wait: Wait,
) -> Result<String> {
    require_confirm("transition issues", params.confirm, params.dry_run)?;
    let reads = async {
        let keys = resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
        let groups = client.bulk_transitions(&keys).await?;
        ensure_every_issue_grouped(&keys, &groups)?;
        let plan = plan_bulk_transition(&params.transition, &groups)?;
        let body = transition_request_body(&plan, params.send_notification.unwrap_or(true));
        Ok((keys.len(), body))
    };
    let (count, body) = wait.call.read_before_submitting(reads).await?;
    submit_yaml(
        client,
        BulkOperation::Transition,
        body,
        count,
        None,
        params.dry_run,
        wait,
    )
    .await
}

pub(crate) async fn bulk_transition_list_yaml(
    client: &AtlassianClient,
    params: &BulkTransitionListParams,
) -> Result<String> {
    let keys = resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
    let groups = client.bulk_transitions(&keys).await?;
    serde_norway::to_string(&groups).context("Failed to serialize transitions as YAML")
}

pub(crate) async fn bulk_edit_yaml(
    client: &AtlassianClient,
    params: &BulkEditParams,
    wait: Wait,
) -> Result<String> {
    require_confirm("edit issues", params.confirm, params.dry_run)?;
    let field_edits = field_edits_from_maps([
        (FieldEditOp::Set, &params.set_fields),
        (FieldEditOp::Add, &params.add_fields),
        (FieldEditOp::Remove, &params.remove_fields),
    ]);
    let explicit_actions = params.actions.as_ref().filter(|a| !a.is_empty());
    let reads = async {
        let (keys, edits, actions, removals) = match (&params.edits, field_edits.is_empty()) {
            (Some(_), false) => {
                bail!("Pass `edits` or `set_fields`/`add_fields`/`remove_fields`, not both")
            }
            (None, true) => bail!(
                "Name the change: pass `set_fields`, `add_fields` or `remove_fields`, or Jira's \
                 `editedFieldsInput` as `edits`"
            ),
            (Some(edits), true) => {
                let mut edits = edits.clone();
                fill_value_local_ids(&mut edits);
                check_documents(&edits).context("The `edits` cannot be sent")?;
                check_value_schema(&edits, &[]).context("The `edits` cannot be sent")?;
                AttachmentRefs::of_value(&edits)
                    .check(&AttachmentRefs::default())
                    .context("The `edits` cannot be sent")?;
                let actions = match explicit_actions {
                    Some(actions) => actions.clone(),
                    None => derive_edit_actions(&edits)?,
                };
                let keys =
                    resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
                let removals = check_bulk_ids(client, &keys, &edits, &actions).await?;
                (keys, edits, actions, removals)
            }
            (None, false) => {
                if explicit_actions.is_some() {
                    bail!("`actions` goes with `edits`; the `*_fields` maps name their own fields");
                }
                let keys =
                    resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
                let (edits, actions) = resolve_field_edits(client, &keys, &field_edits).await?;
                (keys, edits, actions, Vec::new())
            }
        };
        check_bulk_held_versions(client, &keys, &edits, &actions, &removals).await?;
        check_bulk_comment(client, &keys, &edits, &actions, Caller::Mcp).await?;
        let body = edit_request_body(
            &keys,
            &edits,
            &actions,
            params.send_notification.unwrap_or(true),
        );
        Ok((keys.len(), body))
    };
    let (count, body) = wait.call.read_before_submitting(reads).await?;
    submit_yaml(
        client,
        BulkOperation::Edit,
        body,
        count,
        None,
        params.dry_run,
        wait,
    )
    .await
}

/// The dry run of a bulk move, delete, watch or unwatch: the request, with how
/// many issues the selection matched, so the caller sees what the call would
/// change before making it.
#[derive(Debug, Serialize)]
struct BulkSelectionDryRun {
    /// Always `true`.
    dry_run: bool,
    /// What the call would do, naming up to ten of the issues (and of the
    /// sub-tasks a move or delete takes with them).
    outcome: String,
    /// How many issues the call would change: for a delete, the selected
    /// issues and their sub-tasks; for a move, the selected issues, as the
    /// confirmed call counts them.
    issue_count: usize,
    /// For a delete, how many of those are sub-tasks of the selected issues;
    /// for a move, how many sub-tasks the selected issues have besides them.
    #[serde(skip_serializing_if = "Option::is_none")]
    subtask_count: Option<usize>,
    /// What a move does to those sub-tasks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subtask_notes: Vec<String>,
    /// `POST`.
    method: &'static str,
    /// The API path.
    path: &'static str,
    /// The request body.
    body: serde_json::Value,
}

/// Renders a [`BulkSelectionDryRun`].
fn selection_dry_run_yaml(preview: &BulkSelectionDryRun) -> Result<String> {
    serde_norway::to_string(preview).context("Failed to serialize dry-run preview as YAML")
}

pub(crate) async fn bulk_delete_yaml(
    client: &AtlassianClient,
    params: &BulkDeleteParams,
    wait: Wait,
) -> Result<String> {
    check_delete_params(params)?;
    let reads = async {
        let keys = resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
        // This also refuses a selected issue that cannot be read.
        let by_query = params.keys.is_empty();
        let subtasks = client.bulk_delete_subtasks(&keys, by_query).await?;
        Ok((keys, subtasks))
    };
    let (keys, subtasks) = wait.call.read_before_submitting(reads).await?;
    let total = keys.len() + subtasks.len();
    if let Some(expected) = params.expected_issue_count {
        if expected != total {
            bail!(
                "Refusing to delete: the selection now matches {} with {}, {total} in all, not \
                 the {expected} expected, so nothing was deleted. Run the dry run again to see \
                 what it matches.",
                issue_count(keys.len()),
                subtask_count(subtasks.len())
            );
        }
    }
    let body = delete_request_body(&keys, params.send_notification.unwrap_or(true));
    if params.dry_run {
        return selection_dry_run_yaml(&BulkSelectionDryRun {
            dry_run: true,
            outcome: format!(
                "{} would be deleted permanently.",
                describe_delete(&issue_count(keys.len()), &keys, &subtasks)
            ),
            issue_count: total,
            subtask_count: Some(subtasks.len()),
            subtask_notes: Vec::new(),
            method: "POST",
            path: BulkOperation::Delete.path(),
            body,
        });
    }
    submit_yaml(
        client,
        BulkOperation::Delete,
        body,
        total,
        Some(subtasks.len()),
        false,
        wait,
    )
    .await
}

/// Refuses a bulk delete without `confirm: true`, unless it is a dry run, and
/// a confirmed delete by `jql` without `expected_issue_count`: the query runs
/// again on the confirmed call, and must not delete issues that started
/// matching after the dry run.
fn check_delete_params(params: &BulkDeleteParams) -> Result<()> {
    if params.dry_run {
        return Ok(());
    }
    if !params.confirm {
        bail!(
            "Refusing to delete issues: a bulk delete is permanent. Pass `dry_run: true` to see \
             how many issues the selection matches, then `confirm: true` to delete them."
        );
    }
    let by_jql = params.jql.as_deref().is_some_and(|q| !q.trim().is_empty());
    if by_jql && params.expected_issue_count.is_none() {
        bail!(
            "Refusing to delete issues by `jql` without `expected_issue_count`: run the call with \
             `dry_run: true` first and pass the `issue_count` it returns, so issues that start \
             matching after the preview are not deleted."
        );
    }
    Ok(())
}

/// Adds (`Watch`) or removes (`Unwatch`) the caller's watch on the selected
/// issues.
pub(crate) async fn bulk_watch_yaml(
    client: &AtlassianClient,
    operation: BulkOperation,
    params: &BulkWatchParams,
    wait: Wait,
) -> Result<String> {
    let reads = resolve_issue_selection(client, &params.keys, params.jql.as_deref());
    let keys = wait.call.read_before_submitting(reads).await?;
    let body = watch_request_body(&keys);
    if params.dry_run {
        let outcome = if operation == BulkOperation::Unwatch {
            "would be unwatched"
        } else {
            "would be watched"
        };
        return selection_dry_run_yaml(&BulkSelectionDryRun {
            dry_run: true,
            outcome: format!(
                "{} {outcome}: {}.",
                issue_count(keys.len()),
                describe_keys(&keys)
            ),
            issue_count: keys.len(),
            subtask_count: None,
            subtask_notes: Vec::new(),
            method: "POST",
            path: operation.path(),
            body,
        });
    }
    submit_yaml(client, operation, body, keys.len(), None, false, wait).await
}

pub(crate) async fn bulk_fields_yaml(
    client: &AtlassianClient,
    params: &BulkFieldsParams,
) -> Result<String> {
    let keys = resolve_issue_selection(client, &params.keys, params.jql.as_deref()).await?;
    let fields = client
        .bulk_editable_fields(&keys, params.search.as_deref())
        .await?;
    serde_norway::to_string(&fields).context("Failed to serialize fields as YAML")
}

pub(crate) async fn bulk_status_yaml(client: &AtlassianClient, task_id: &str) -> Result<String> {
    let progress = client.bulk_task_progress(task_id).await?;
    serde_norway::to_string(&progress).context("Failed to serialize the task as YAML")
}

/// The answer of a read.
fn ok_text(text: String) -> Result<CallToolResult, McpError> {
    Ok(build_truncated_result(text))
}

/// The answer of a bulk write: a dry run's preview, capped as any answer is,
/// or the report of the submitted task, of which the cap cuts only the
/// reasons issues failed (`progress.failed_issues`). The rest says what was
/// submitted and which issues it changed, and stays small: Jira takes at most
/// 1,000 issues a task.
fn submitted_result(dry_run: bool, yaml: String) -> Result<CallToolResult, McpError> {
    if dry_run {
        return ok_text(yaml);
    }
    let record = record_end(&yaml);
    Ok(build_record_result(yaml, 0..record))
}

/// Where the record of a [`SubmittedReport`] in YAML ends: at the
/// `failed_issues` key of its `progress`, if it has one. Only that key is
/// indented two spaces under the report's own `progress`.
fn record_end(report: &str) -> usize {
    report
        .find("\nprogress:\n")
        .and_then(|progress| {
            report[progress..]
                .find("\n  failed_issues:\n")
                .map(|failed| progress + failed + 1)
        })
        .unwrap_or(report.len())
}

// ── tool router ────────────────────────────────────────────────────────────

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_bulk_tool_router` fn.
#[tool_router(router = jira_bulk_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: move issues to another project, issue type or parent.
    #[tool(
        description = "Move JIRA issues to another project, issue type or parent, as a Jira \
                       bulk move: use it for a project change or an issue type a field edit \
                       rejects. Select issues with `keys` or `jql` (1 to 1,000). `issue_type` \
                       is a name or ID the destination project offers; `parent` is required \
                       for a subtask type. Field values are kept; statuses the target workflow \
                       lacks go to its initial status; subtasks follow their parent, and an \
                       issue converted to a subtask type takes its subtasks under `parent` \
                       too. To choose \
                       instead, `status_map` maps a status the issues are in to a destination \
                       status ({\"In Review\": \"In Progress\"}, names or IDs; then every \
                       status the destination lacks must be mapped; it does not reach \
                       subtasks), \
                       and `fields` gives values for fields the destination requires \
                       ({\"Fix versions\": \"1.0\"}, field and value names or IDs; issues \
                       that have a value keep it). For subtasks that move to another \
                       project with the issues, `subtask_type` names their type there, \
                       `subtask_status_map` maps their statuses and `subtask_fields` gives \
                       values for the fields it requires. `keys` or `jql` may not select \
                       both standard issues and subtasks. \
                       Requires \
                       `confirm: true`; `dry_run: true` returns the request instead, with an \
                       `outcome`, `issue_count`, `subtask_count` and `subtask_notes` saying \
                       what happens to the issues' subtasks (which required fields they leave \
                       empty, what they lose) and refusing a `parent` Jira would, so run it \
                       first. \
                       Returns \
                       YAML {operation, issue_count, task_id}, plus `progress` and any \
                       `failure` when `wait: true` (it waits up to 60 s). `send_notification` \
                       defaults to true. \
                       Mirrors `jiraiya jira move`.",
        annotations(
            title = "Move Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_move(
        &self,
        Parameters(params): Parameters<MoveParams>,
    ) -> Result<CallToolResult, McpError> {
        require_confirm("move issues", params.confirm, params.dry_run).map_err(tool_error)?;
        let yaml = (async {
            let (client, _) = create_client()?;
            move_yaml(&client, &params, wait_policy(params.wait)).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: transition many issues at once.
    #[tool(
        description = "Transition many JIRA issues at once (Jira bulk transition). Select \
                       issues with `keys` or `jql` (1 to 1,000). `transition` is a name (any \
                       case) or ID, resolved separately in each workflow the issues use; only \
                       transitions that need no field input are available (see \
                       `jira_bulk_transition_list`). Requires `confirm: true`; `dry_run: \
                       true` returns the request instead. Returns YAML {operation, \
                       issue_count, task_id}, plus `progress` and any `failure` when `wait: \
                       true` (it waits up to 60 s). Mirrors `jiraiya jira bulk transition`.",
        annotations(
            title = "Bulk-transition Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_transition(
        &self,
        Parameters(params): Parameters<BulkTransitionParams>,
    ) -> Result<CallToolResult, McpError> {
        require_confirm("transition issues", params.confirm, params.dry_run).map_err(tool_error)?;
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_transition_yaml(&client, &params, wait_policy(params.wait)).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: list the transitions a set of issues can take in bulk.
    #[tool(
        description = "List the transitions a set of JIRA issues (`keys` or `jql`) can take \
                       in bulk, grouped by workflow: YAML [{issues, transitions: [{id, name, \
                       to_status}], filtered}]. `filtered: true` means some of the workflow's \
                       transitions are left out because they need field input. Mirrors \
                       `jiraiya jira bulk transitions`.",
        annotations(
            title = "List Jira bulk transitions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_transition_list(
        &self,
        Parameters(params): Parameters<BulkTransitionListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_transition_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        ok_text(yaml)
    }

    /// Tool: edit fields on many issues at once.
    #[tool(
        description = "Edit fields on many JIRA issues at once (Jira bulk edit). Select issues \
                       with `keys` or `jql` (1 to 1,000). Name the fields in `set_fields`, \
                       `add_fields` and `remove_fields`: maps of field name (any case) or ID to \
                       a text value read by the field's type, e.g. {\"set_fields\": \
                       {\"Priority\": \"High\", \"Labels\": \"a, b\"}, \"add_fields\": \
                       {\"Labels\": \"triaged\"}}. List fields take comma-separated values \
                       and `set_fields` replaces them (an empty value clears a list, number, date \
                       or user field); add and remove work on labels, components and versions; \
                       priorities, issue types, select options, components and versions are \
                       named or given by ID; rich text is JFM. An edit that sets or adds an \
                       archived version in Fix versions or Affects versions is refused, in a \
                       dry run too, as Jira refuses it. Jira keeps an archived version the \
                       issues hold there when an edit sets, clears or removes either field: \
                       such an edit reads the issues, in a dry run too, and warns of each. \
                       Or pass the API's `editedFieldsInput` object as `edits` (with \
                       optional `actions`, the field IDs to change); a version ID there that \
                       is none of the project's is refused, for Fix versions, Affects versions \
                       or a version picker custom field, as are an archived version removed \
                       from either of the two when none of the issues holds it and component \
                       IDs of which none is the project's. Such a component ID beside a good \
                       one is warned of, as is such a version ID in a \
                       `multipleVersionPickerFields` entry of a version picker custom field. \
                       On a picker of a single version Jira sets the field to what a removal \
                       there lists, so `REMOVE`, and `REMOVE_ALL` listing a version, are \
                       refused: `REMOVE_ALL` with `versions: []` asks Jira to empty the field \
                       (refused if it is required), and `singleVersionPickerFields` sets it. \
                       A version or component option must be `ADD`, `REMOVE`, `REPLACE` or \
                       `REMOVE_ALL`: a number is refused too, though Jira takes `0` to `3` \
                       for them. Refused as well, as Jira refuses them: such an entry without its \
                       list, `version` or `componentId`; `ADD`, `REMOVE` or `REPLACE` with no \
                       value for Fix versions, Affects versions or Components; and on a picker \
                       of one version a misspelt ID such as `1.0`, or `-1` where it is \
                       required. \
                       Edits of \
                       the `comment` field add a comment to each issue, public in a Jira \
                       Service Management project: such an edit reads the issues' projects, in \
                       a dry run too, warns of those, and sends nothing when one cannot be \
                       read. `jira_bulk_fields` lists the fields. Requires `confirm: true`; \
                       `dry_run: true` returns the request \
                       instead. Returns YAML {operation, issue_count, task_id}, plus `progress` \
                       and any `failure` when `wait: true` (it waits up to 60 s). Mirrors \
                       `jiraiya jira bulk edit`.",
        annotations(
            title = "Bulk-edit Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_edit(
        &self,
        Parameters(params): Parameters<BulkEditParams>,
    ) -> Result<CallToolResult, McpError> {
        require_confirm("edit issues", params.confirm, params.dry_run).map_err(tool_error)?;
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_edit_yaml(&client, &params, wait_policy(params.wait)).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: list the fields a set of issues can be bulk edited in.
    #[tool(
        description = "List the fields a set of JIRA issues (`keys` or `jql`) can be bulk \
                       edited in, optionally only those matching `search`: YAML [{id, name, \
                       type, required, multi_select_options, unavailable}]. Use the `id` as a \
                       `fieldId` in `jira_bulk_edit`. Mirrors `jiraiya jira bulk fields`.",
        annotations(
            title = "List Jira bulk-editable fields",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_fields(
        &self,
        Parameters(params): Parameters<BulkFieldsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_fields_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        ok_text(yaml)
    }

    /// Tool: delete many issues at once, permanently.
    #[tool(
        description = "Delete many JIRA issues at once, permanently (Jira bulk delete); they \
                       and their sub-tasks cannot be restored. Select issues with `keys` or \
                       `jql` (1 to 1,000); a key that names no issue you can see is refused, \
                       naming it. Requires `confirm: true`; first call with \
                       `dry_run: true`, which returns YAML {dry_run, outcome, issue_count, \
                       subtask_count, method, path, body}: `outcome` names up to ten of the \
                       selected issues and of their sub-tasks, and `issue_count` counts both. \
                       With `jql`, the confirmed call also needs `expected_issue_count` (the \
                       dry run's `issue_count`) and refuses when the issues and their \
                       sub-tasks now come to a different number. Returns YAML \
                       {operation, issue_count, subtask_count, task_id}, plus `progress` and \
                       any `failure` when `wait: true` (it waits up to 60 s). `issue_count` \
                       again counts the issues and their sub-tasks, but Jira's \
                       `progress.total_issue_count` counts the selected issues only and \
                       leaves the sub-tasks out, so a complete delete normally reports it \
                       `subtask_count` lower. `send_notification` defaults to true. Mirrors \
                       `jiraiya jira bulk delete`.",
        annotations(
            title = "Bulk-delete Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_delete(
        &self,
        Parameters(params): Parameters<BulkDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        check_delete_params(&params).map_err(tool_error)?;
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_delete_yaml(&client, &params, wait_policy(params.wait)).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: watch many issues at once.
    #[tool(
        description = "Watch many JIRA issues at once (Jira bulk watch): the caller becomes a \
                       watcher of each. Select issues with `keys` or `jql` (1 to 1,000). Sends \
                       no notification and needs no `confirm`; `dry_run: true` returns the \
                       request and how many issues matched instead. Returns YAML {operation, \
                       issue_count, task_id}, plus \
                       `progress` and any `failure` when `wait: true` (it waits up to 60 s). \
                       Mirrors `jiraiya jira bulk watch`.",
        annotations(
            title = "Bulk-watch Jira issues",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_watch(
        &self,
        Parameters(params): Parameters<BulkWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_watch_yaml(
                &client,
                BulkOperation::Watch,
                &params,
                wait_policy(params.wait),
            )
            .await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: stop watching many issues at once.
    #[tool(
        description = "Stop watching many JIRA issues at once (Jira bulk unwatch): the caller \
                       is removed as a watcher of each. Select issues with `keys` or `jql` (1 \
                       to 1,000). Sends no notification and needs no `confirm`; `dry_run: \
                       true` returns the request and how many issues matched instead. Returns \
                       YAML {operation, \
                       issue_count, task_id}, plus `progress` and any `failure` when `wait: \
                       true` (it waits up to 60 s). Mirrors `jiraiya jira bulk unwatch`.",
        annotations(
            title = "Bulk-unwatch Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_unwatch(
        &self,
        Parameters(params): Parameters<BulkWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_watch_yaml(
                &client,
                BulkOperation::Unwatch,
                &params,
                wait_policy(params.wait),
            )
            .await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        submitted_result(params.dry_run, yaml)
    }

    /// Tool: show a bulk task's progress or result.
    #[tool(
        description = "Show the progress or result of a JIRA bulk task (from `jira_move`, \
                       `jira_bulk_transition`, `jira_bulk_edit`, `jira_bulk_delete`, \
                       `jira_bulk_watch` or `jira_bulk_unwatch`): YAML {task_id, status \
                       (ENQUEUED, RUNNING, COMPLETE, FAILED, CANCELLED, ...), \
                       progress_percent, total_issue_count, \
                       invalid_or_inaccessible_issue_count, created, started, updated, \
                       processed_issue_ids, failed_issues}. For a `jira_bulk_delete` task, `total_issue_count` is Jira's \
                       count of the selected issues only: it leaves out the sub-tasks deleted \
                       with them, which that call's `issue_count` includes. Mirrors `jiraiya \
                       jira bulk status`.",
        annotations(
            title = "Show Jira bulk task status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_bulk_status(
        &self,
        Parameters(params): Parameters<BulkStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            bulk_status_yaml(&client, &params.task_id).await
        })
        .await
        .map_err(tool_error)?;
        ok_text(yaml)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_move_subtasks::tests::{mount_parents, mount_place, parent};
    use crate::mcp::cancel::with_task_call;
    use crate::test_support::oauth_site::{gateway_path, OAuthSite};
    use crate::test_support::{issue_with_subtasks, mount_delete_read, mount_delete_selection};
    use wiremock::matchers::{body_json, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    /// A quick wait, outside any tool call.
    fn fast() -> Wait {
        Wait {
            poll: Some((Duration::from_millis(5), Duration::from_secs(5))),
            call: TaskCall::default(),
        }
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_string()).collect()
    }

    async fn mount_project(server: &MockServer) {
        crate::test_support::mount_named_keys(server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueTypes": [{"id": "10115", "name": "Story", "subtask": false}],
            })))
            .mount(server)
            .await;
    }

    async fn mount_queue(server: &MockServer, failed: bool) {
        crate::test_support::mount_named_keys(server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "77", "status": "COMPLETE", "progressPercent": 100,
                "totalIssueCount": 1, "processedAccessibleIssues": if failed { vec![] } else { vec![1] },
                "failedAccessibleIssues": if failed {
                    serde_json::json!({"1": ["No permission"]})
                } else {
                    serde_json::json!({})
                },
                "invalidOrInaccessibleIssueCount": 0,
                "created": 1_795_993_223_295_i64,
            })))
            .mount(server)
            .await;
    }

    fn move_params(confirm: bool, dry_run: bool) -> MoveParams {
        MoveParams {
            keys: keys(&["P-1"]),
            jql: None,
            project: "DEST".to_string(),
            issue_type: "story".to_string(),
            parent: None,
            status_map: BTreeMap::new(),
            fields: BTreeMap::new(),
            subtask_type: None,
            subtask_status_map: BTreeMap::new(),
            subtask_fields: BTreeMap::new(),
            send_notification: Some(false),
            wait: false,
            dry_run,
            confirm,
        }
    }

    #[tokio::test]
    async fn move_refuses_without_confirm_before_any_request() {
        let client = mock_client("http://127.0.0.1:1");
        let err = move_yaml(&client, &move_params(false, false), Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Refusing to move issues"), "{err}");
        assert!(err.contains("`confirm: true`"), "{err}");
    }

    #[tokio::test]
    async fn move_dry_run_returns_the_request() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(&server, vec![parent("P-1", "P", &[])]).await;
        let client = mock_client(&server.uri());
        let yaml = move_yaml(&client, &move_params(false, true), Wait::default())
            .await
            .unwrap();
        assert!(
            yaml.starts_with(
                "dry_run: true\noutcome: 1 issue (P-1) would be moved to DEST as Story.\n\
                 issue_count: 1\nsubtask_count: 0\nmethod: POST\n\
                 path: /rest/api/3/bulk/issues/move\n"
            ),
            "{yaml}"
        );
        assert!(yaml.contains("DEST,10115:"), "{yaml}");
        assert!(yaml.contains("sendBulkNotification: false"), "{yaml}");
    }

    #[tokio::test]
    async fn move_dry_run_tells_what_happens_to_the_subtasks() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        mount_place(&server, "DEST-9", "DEST", 1).await;
        let client = mock_client(&server.uri());
        let mut params = move_params(false, true);
        params.parent = Some("DEST-9".to_string());
        let yaml = move_yaml(&client, &params, Wait::default()).await.unwrap();
        assert!(
            yaml.starts_with(
                "dry_run: true\noutcome: 1 issue (P-1) and its 1 sub-task (P-2) would be moved to \
                 DEST as Story under DEST-9.\nissue_count: 1\nsubtask_count: 1\n\
                 subtask_notes:\n- Sub-task P-2 moves to DEST with its parent.\n\
                 - Project DEST has no subtask type for P-2, so expect Jira to refuse the move.\n\
                 method: POST\n"
            ),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn move_dry_run_refuses_what_jira_would() {
        // rust-works/jiraiya#741.
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(&server, vec![parent("P-1", "P", &[])]).await;
        mount_place(&server, "DEST-9", "DEST", -1).await;
        let client = mock_client(&server.uri());
        let mut params = move_params(false, true);
        params.parent = Some("DEST-9".to_string());
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("DEST-9 is a sub-task"), "{err}");

        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![
                serde_json::json!({"id": "1", "key": "P-1", "fields": {
                    "issuetype": {"subtask": false},
                }}),
                serde_json::json!({"id": "2", "key": "P-2", "fields": {
                    "issuetype": {"subtask": true}, "parent": {"key": "P-9"},
                }}),
            ],
        )
        .await;
        let client = mock_client(&server.uri());
        let mut params = move_params(false, true);
        params.keys = keys(&["P-1", "P-2"]);
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Sub-task P-2 cannot move in one move with P-1:"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn move_maps_the_subtasks_as_chosen() {
        // rust-works/jiraiya#658.
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "20", "key": "DEST",
                "issueTypes": [
                    {"id": "10113", "name": "Subtask", "subtask": true},
                    {"id": "10115", "name": "Story", "subtask": false},
                ],
            })))
            .mount(&server)
            .await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        crate::test_support::mount_create_screen(
            &server,
            "DEST",
            "Subtask",
            serde_json::json!({"labels": {
                "name": "Labels", "required": true,
                "schema": {"type": "array", "items": "string", "system": "labels"}
            }}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "2", "key": "P-2", "fields": {}}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_partial_json(
                serde_json::json!({"targetToSourcesMapping": {
                    "DEST,10113": {
                        "issueIdsOrKeys": ["P-2"],
                        "targetMandatoryFields": [{"fields": {
                            "labels": {"retain": true, "type": "raw", "value": ["a"]}
                        }}],
                    },
                }}),
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = move_params(true, false);
        params.subtask_fields = BTreeMap::from([("Labels".to_string(), "a".to_string())]);
        let yaml = move_yaml(&client, &params, Wait::default()).await.unwrap();
        assert!(yaml.contains("task_id: '77'"), "{yaml}");

        // A status mapping of the sub-tasks goes with their entry
        // (rust-works/jiraiya#742); one that cannot be applied moves nothing.
        params.subtask_status_map = BTreeMap::from([("Review".to_string(), "Done".to_string())]);
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Project DEST lists no statuses for issue type \"Subtask\""),
            "{err}"
        );
        params.subtask_status_map = BTreeMap::from([("Review".to_string(), String::new())]);
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("A status mapping needs a status on both sides"),
            "{err}"
        );
        params.subtask_status_map = BTreeMap::new();

        params.dry_run = true;
        params.subtask_type = Some("Subtask".to_string());
        let yaml = move_yaml(&client, &params, Wait::default()).await.unwrap();
        assert!(yaml.contains("DEST,10113:"), "{yaml}");
        assert!(yaml.contains("inferSubtaskTypeDefault: false"), "{yaml}");
        assert!(!yaml.contains("leave empty"), "{yaml}");
    }

    #[tokio::test]
    async fn move_dry_run_resolves_status_and_field_mappings() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        crate::cli::atlassian::jira::move_issue::tests::mount_mapping_reads(&server).await;
        mount_parents(
            &server,
            vec![parent("P-1", "P", &[]), parent("P-2", "P", &[])],
        )
        .await;
        let client = mock_client(&server.uri());
        let mut params = move_params(false, true);
        params.keys = keys(&["P-1", "P-2"]);
        params.status_map = BTreeMap::from([(" Review ".to_string(), "4".to_string())]);
        params.fields = BTreeMap::from([
            ("Description".to_string(), "# Why".to_string()),
            ("team".to_string(), "RED".to_string()),
        ]);
        let yaml = move_yaml(&client, &params, Wait::default()).await.unwrap();
        assert!(
            yaml.contains("customfield_10100:\n            retain: true\n            type: raw\n            value:\n            - '10200'"),
            "{yaml}"
        );
        assert!(yaml.contains("inferStatusDefaults: false"), "{yaml}");
        assert!(yaml.contains("inferFieldDefaults: false"), "{yaml}");
        assert!(
            yaml.contains("statuses:\n          '4':\n          - '1'"),
            "{yaml}"
        );
        assert!(yaml.contains("type: adf"), "{yaml}");
        assert!(yaml.contains("type: heading"), "{yaml}");

        params.status_map = BTreeMap::from([("Review".to_string(), " ".to_string())]);
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("needs a status on both sides"),
            "{err}"
        );

        params.status_map = BTreeMap::new();
        params.fields = BTreeMap::from([("Description".to_string(), String::new())]);
        let err = move_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Give a value for field \"Description\""),
            "{err}"
        );
    }

    #[tokio::test]
    async fn move_submits_and_waits() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": false,
                "targetToSourcesMapping": {"DEST,10115": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": true,
                    "inferSubtaskTypeDefault": true,
                    "issueIdsOrKeys": ["P-1"],
                }},
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_queue(&server, false).await;
        let client = mock_client(&server.uri());
        let yaml = move_yaml(&client, &move_params(true, false), fast())
            .await
            .unwrap();
        assert!(yaml.contains("operation: move"), "{yaml}");
        assert!(yaml.contains("issue_count: 1"), "{yaml}");
        assert!(yaml.contains("task_id: '77'"), "{yaml}");
        assert!(yaml.contains("status: COMPLETE"), "{yaml}");
        assert!(!yaml.contains("failure"), "{yaml}");
    }

    #[tokio::test]
    async fn transition_reports_a_failed_issue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{"issues": ["P-1"], "transitions": [
                    {"transitionId": 41, "transitionName": "Done"}]}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": true,
                "bulkTransitionInputs": [
                    {"selectedIssueIdsOrKeys": ["P-1"], "transitionId": "41"}],
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_queue(&server, true).await;
        let client = mock_client(&server.uri());
        let params = BulkTransitionParams {
            keys: keys(&["P-1"]),
            jql: None,
            transition: "done".to_string(),
            send_notification: None,
            wait: true,
            dry_run: false,
            confirm: true,
        };
        let yaml = bulk_transition_yaml(&client, &params, fast())
            .await
            .unwrap();
        assert!(yaml.contains("No permission"), "{yaml}");
        assert!(
            yaml.contains("failure: Bulk task 77 completed, but failed on 1 issue"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn transition_without_wait_returns_the_task() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{"issues": ["P-1"], "transitions": [
                    {"transitionId": 41, "transitionName": "Done"}]}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = BulkTransitionParams {
            keys: keys(&["P-1"]),
            jql: None,
            transition: "41".to_string(),
            send_notification: None,
            wait: false,
            dry_run: false,
            confirm: true,
        };
        let yaml = bulk_transition_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("operation: transition"), "{yaml}");
        assert!(!yaml.contains("progress"), "{yaml}");
        let list = bulk_transition_list_yaml(
            &client,
            &BulkTransitionListParams {
                keys: keys(&["P-1"]),
                jql: None,
            },
        )
        .await
        .unwrap();
        assert!(list.contains("name: Done"), "{list}");
    }

    #[tokio::test]
    async fn edit_derives_actions_and_honours_explicit_ones() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {"priority": {"priorityId": "2"}},
                "selectedActions": ["priority"],
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = BulkEditParams {
            keys: keys(&["P-1"]),
            jql: None,
            edits: Some(serde_json::json!({"priority": {"priorityId": "2"}})),
            set_fields: BTreeMap::new(),
            add_fields: BTreeMap::new(),
            remove_fields: BTreeMap::new(),
            actions: None,
            send_notification: None,
            wait: false,
            dry_run: false,
            confirm: true,
        };
        let yaml = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("operation: edit"), "{yaml}");

        params.actions = Some(keys(&["customfield_1"]));
        params.dry_run = true;
        params.confirm = false;
        let preview = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(preview.contains("- customfield_1"), "{preview}");

        params.confirm = false;
        params.dry_run = false;
        let err = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Refusing to edit issues"), "{err}");
    }

    /// Issue rust-works/jiraiya#757: raw `edits` of the `comment` field add
    /// a comment to each issue, which a Service Management project's
    /// customers see.
    #[tokio::test]
    async fn bulk_edit_warns_of_a_comment_that_customers_see() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(
                serde_json::json!({"fields": ["project"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "1", "key": "P-1",
                            "fields": {"project": {"projectTypeKey": "service_desk"}}}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = field_edit_params(&[], &[]);
        params.edits = Some(serde_json::json!({"richTextFields": [{
            "fieldId": "comment",
            "richText": {"adfValue": {"version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "note"}]}
            ]}}
        }]}));
        params.dry_run = true;
        let (preview, warned) = crate::atlassian::warnings::collect(Box::pin(bulk_edit_yaml(
            &client,
            &params,
            Wait::default(),
        )))
        .await;
        let preview = preview.unwrap();
        assert!(preview.contains("- comment"), "{preview}");
        assert_eq!(warned.len(), 1, "{warned:?}");
        let warning = &warned[0];
        assert!(warning.contains("where it is public"), "{warning}");
        assert!(warning.contains("(P-1)"), "{warning}");
        assert!(warning.contains("`internal: true`"), "{warning}");
        assert!(crate::test_support::writes_sent(&server)
            .await
            .iter()
            .all(|sent| sent.ends_with("/issue/bulkfetch")));
    }

    #[tokio::test]
    async fn bulk_edit_refuses_edits_holding_a_mark_jira_refuses() {
        // Nothing listens there: a request would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let mut params = field_edit_params(&[], &[]);
        params.edits = Some(serde_json::json!({"richTextFields": [{
            "fieldId": "environment",
            "richText": {"adfValue": {"version": 1, "type": "doc", "content": [
                {"type": "rule", "marks": [{"type": "breakout", "attrs": {"mode": "wide"}}]}
            ]}}
        }]}));
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let err = bulk_edit_yaml(&client, &params, Wait::default())
                .await
                .unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.starts_with("The `edits` cannot be sent: Jira refuses"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_edit_refuses_edits_holding_an_attachment_image() {
        // Nothing listens there: a request would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let mut params = field_edit_params(&[], &[]);
        params.edits = Some(serde_json::json!({"richTextFields": [{
            "fieldId": "environment",
            "richText": {"adfValue": {"version": 1, "type": "doc", "content": [
                {"type": "mediaSingle", "content": [
                    {"type": "media", "attrs": {"type": "external", "url": "attachment:a.png"}}
                ]}
            ]}}
        }]}));
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let err = bulk_edit_yaml(&client, &params, Wait::default())
                .await
                .unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.starts_with("The `edits` cannot be sent: Refused to send"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_edit_refuses_edits_holding_an_invalid_document() {
        // Issue rust-works/jiraiya#914. Nothing listens there: a request
        // would fail with another error.
        let client = mock_client("http://127.0.0.1:1");
        let mut params = field_edit_params(&[], &[]);
        params.edits = Some(serde_json::json!({"richTextFields": [{
            "fieldId": "environment",
            "richText": {"adfValue": crate::test_support::expand_in_panel_body("a")}
        }]}));
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let err = bulk_edit_yaml(&client, &params, Wait::default())
                .await
                .unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.starts_with(
                    "The `edits` cannot be sent: The field `environment` cannot be sent: \
                     invalid ADF nesting"
                ),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_edit_gives_a_document_in_the_edits_local_ids() {
        // Issue rust-works/jiraiya#939.
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = field_edit_params(&[], &[]);
        params.edits = Some(serde_json::json!({"richTextFields": [{
            "fieldId": "environment",
            "richText": {"adfValue": crate::test_support::task_and_decision_body(false)}
        }]}));
        let filled = crate::test_support::task_and_decision_body(true);
        for dry_run in [true, false] {
            params.dry_run = dry_run;
            let out = bulk_edit_yaml(&client, &params, Wait::default())
                .await
                .unwrap();
            if dry_run {
                assert_eq!(out.matches("localId: ''").count(), 4, "{out}");
            }
        }
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/rest/api/3/bulk/issues/fields")
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["editedFieldsInput"]["richTextFields"][0]["richText"]["adfValue"],
            filled
        );
    }

    fn field_edit_params(set: &[(&str, &str)], add: &[(&str, &str)]) -> BulkEditParams {
        let map = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        BulkEditParams {
            keys: keys(&["P-1"]),
            jql: None,
            edits: None,
            set_fields: map(set),
            add_fields: map(add),
            remove_fields: BTreeMap::new(),
            actions: None,
            send_notification: Some(false),
            wait: false,
            dry_run: false,
            confirm: true,
        }
    }

    #[tokio::test]
    async fn edit_by_field_name_sends_the_resolved_buckets() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "labels", "name": "Labels", "type": "labels"},
                    {"id": "customfield_1", "name": "Story points",
                     "type": "com.pyxis.greenhopper.jira:jsw-story-points"},
                ],
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {
                    "clearableNumberFields": [{"fieldId": "customfield_1", "value": 3}],
                    "labelsFields": [{"fieldId": "labels",
                        "bulkEditMultiSelectFieldOption": "REMOVE",
                        "labels": [{"name": "stale"}]}],
                },
                "selectedActions": ["customfield_1", "labels"],
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = field_edit_params(&[("story points", "3")], &[]);
        params.remove_fields = BTreeMap::from([("Labels".to_string(), "stale".to_string())]);
        let yaml = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("task_id: '77'"), "{yaml}");

        // A dry run reads the fields too, and shows the request.
        params.dry_run = true;
        params.confirm = false;
        let preview = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(preview.contains("clearableNumberFields"), "{preview}");
    }

    #[tokio::test]
    async fn edit_names_components_and_versions_from_the_project() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "components", "name": "Components", "type": "components"},
                    {"id": "fixVersions", "name": "Fix versions", "type": "fixVersions"},
                ],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/components"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "10002", "name": "API"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "10004", "name": "v1"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(body_json(serde_json::json!({
                "editedFieldsInput": {
                    "multiselectComponents": {"fieldId": "components",
                        "bulkEditMultiSelectFieldOption": "REPLACE",
                        "components": [{"componentId": 10002}]},
                    "multipleVersionPickerFields": [{"fieldId": "fixVersions",
                        "bulkEditMultiSelectFieldOption": "ADD",
                        "versions": [{"versionId": "10004"}]}],
                },
                "selectedActions": ["components", "fixVersions"],
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = field_edit_params(&[("Components", "api")], &[("Fix versions", "V1")]);
        let yaml = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("task_id: '77'"), "{yaml}");
    }

    #[tokio::test]
    async fn edit_refuses_a_user_that_is_not_an_account_id() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [{"id": "assignee", "name": "Assignee", "type": "assignee"}],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = field_edit_params(&[("Assignee", "Alice Smith")], &[]);
        let err = format!(
            "{:#}",
            bulk_edit_yaml(&client, &params, Wait::default())
                .await
                .unwrap_err()
        );
        assert!(
            err.contains("user field 'Assignee': \"Alice Smith\" is not an account ID: "),
            "{err}"
        );
        // Nothing but reads, one of them of the issues named.
        let sent = server.received_requests().await.unwrap();
        assert!(
            sent.iter().all(
                |r| r.method.as_str() == "GET" || r.url.path() == "/rest/api/3/issue/bulkfetch"
            ),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn edit_takes_edits_or_field_maps_but_not_both() {
        let client = mock_client("http://127.0.0.1:1");
        let mut params = field_edit_params(&[("Labels", "a")], &[]);
        params.edits = Some(serde_json::json!({"priority": {"priorityId": "2"}}));
        let err = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");

        let params = field_edit_params(&[], &[]);
        let err = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Name the change"), "{err}");

        let mut params = field_edit_params(&[], &[("Labels", "a")]);
        params.actions = Some(keys(&["labels"]));
        let err = bulk_edit_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("`actions` goes with `edits`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn fields_and_status_render_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [{"id": "labels", "name": "Labels", "type": "labels",
                            "multiSelectFieldOptions": ["ADD"]}],
            })))
            .mount(&server)
            .await;
        mount_queue(&server, false).await;
        let client = mock_client(&server.uri());
        let fields = bulk_fields_yaml(
            &client,
            &BulkFieldsParams {
                keys: keys(&["P-1"]),
                jql: None,
                search: Some("lab".to_string()),
            },
        )
        .await
        .unwrap();
        assert!(fields.contains("id: labels"), "{fields}");
        assert!(fields.contains("- ADD"), "{fields}");
        let status = bulk_status_yaml(&client, "77").await.unwrap();
        assert!(status.contains("status: COMPLETE"), "{status}");
        assert!(
            status.contains("created: 2026-11-29T23:00:23.295Z"),
            "{status}"
        );
    }

    #[tokio::test]
    async fn a_failed_wait_still_returns_the_task_id() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let yaml = move_yaml(&client, &move_params(true, false), fast())
            .await
            .unwrap();
        assert!(yaml.contains("task_id: '77'"), "{yaml}");
        assert!(
            yaml.contains("failure: 'The task was submitted, but waiting for it failed"),
            "{yaml}"
        );
        assert!(!yaml.contains("progress:"), "{yaml}");
    }

    #[tokio::test]
    async fn transition_refuses_issues_jira_left_out() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{"issues": ["P-1"], "transitions": [
                    {"transitionId": 41, "transitionName": "Done"}]}],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let params = BulkTransitionParams {
            keys: keys(&["P-1", "P-3"]),
            jql: None,
            transition: "Done".to_string(),
            send_notification: None,
            wait: false,
            dry_run: true,
            confirm: false,
        };
        let err = bulk_transition_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no bulk transition for 1 issue (P-3)"),
            "{err}"
        );
    }

    // ── delete, watch and unwatch ──────────────────────────────────────────

    fn delete_params(confirm: bool, dry_run: bool) -> BulkDeleteParams {
        BulkDeleteParams {
            keys: keys(&["P-1", "P-2"]),
            jql: None,
            send_notification: Some(false),
            expected_issue_count: None,
            wait: false,
            dry_run,
            confirm,
        }
    }

    fn watch_params(dry_run: bool, wait: bool) -> BulkWatchParams {
        BulkWatchParams {
            keys: keys(&["P-1", "P-2"]),
            jql: None,
            wait,
            dry_run,
        }
    }

    /// Fails the test if any bulk delete request is sent.
    async fn refuse_deletes(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn delete_refuses_without_confirm_before_any_request() {
        let client = mock_client("http://127.0.0.1:1");
        let err = bulk_delete_yaml(&client, &delete_params(false, false), Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Refusing to delete issues"), "{err}");
        assert!(err.contains("`confirm: true`"), "{err}");
        assert!(err.contains("`dry_run: true`"), "{err}");
    }

    #[tokio::test]
    async fn delete_dry_run_counts_the_issues_the_query_matched_and_their_subtasks() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(serde_json::json!({"jql": "project = P"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"key": "P-1", "fields": {"summary": "a"}},
                    {"key": "P-2", "fields": {"summary": "b"}},
                    {"key": "P-3", "fields": {"summary": "c"}},
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;
        // P-3 is a sub-task the query selected itself, so it is counted once.
        mount_delete_selection(&server, &["P-1", "P-2", "P-3"], &["P-3", "P-9"]).await;
        refuse_deletes(&server).await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(false, true);
        params.keys = vec![];
        params.jql = Some("project = P".to_string());
        params.send_notification = None;
        let yaml = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\n\
             outcome: 3 issues (P-1, P-2, P-3) and their 1 sub-task (P-9) would be deleted permanently.\n\
             issue_count: 4\n\
             subtask_count: 1\n\
             method: POST\n\
             path: /rest/api/3/bulk/issues/delete\n\
             body:\n  \
               selectedIssueIdsOrKeys:\n  - P-1\n  - P-2\n  - P-3\n  \
               sendBulkNotification: true\n"
        );
    }

    /// rust-works/jiraiya#490: a key Jira does not know is refused, named,
    /// in a dry run and a confirmed call alike, and nothing is sent.
    #[tokio::test]
    async fn delete_refuses_keys_that_name_no_issue() {
        for (confirm, dry_run) in [(false, true), (true, false)] {
            let server = MockServer::start().await;
            mount_delete_read(
                &server,
                &["P-1", "P-2"],
                vec![issue_with_subtasks("10002", "P-2", &[])],
            )
            .await;
            refuse_deletes(&server).await;
            let client = mock_client(&server.uri());
            let err = bulk_delete_yaml(&client, &delete_params(confirm, dry_run), Wait::default())
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "P-1 does not exist, or you cannot see it, so nothing was deleted"
            );
        }
    }

    #[tokio::test]
    async fn delete_refuses_an_empty_selection_even_when_confirmed() {
        let server = MockServer::start().await;
        refuse_deletes(&server).await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(true, false);
        params.keys = keys(&[" ", ""]);
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Name the issues"), "{err}");
        params.keys = keys(&["P-1"]);
        params.jql = Some("project = P".to_string());
        params.expected_issue_count = Some(1);
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
    }

    /// Answers the JQL search with `n` issues, `P-1` to `P-n`.
    async fn mount_search(server: &MockServer, n: usize) {
        let issues: Vec<_> = (1..=n)
            .map(|i| serde_json::json!({"key": format!("P-{i}"), "fields": {"summary": "s"}}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": issues})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_confirmed_delete_by_jql_needs_the_expected_count() {
        let client = mock_client("http://127.0.0.1:1");
        let mut params = delete_params(true, false);
        params.keys = vec![];
        params.jql = Some("project = P".to_string());
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("without `expected_issue_count`"), "{err}");
        let err = JiraiyaServer::new()
            .jira_bulk_delete(Parameters(params))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("without `expected_issue_count`"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_delete_refuses_when_the_selection_no_longer_matches_the_count() {
        let server = MockServer::start().await;
        mount_search(&server, 5).await;
        mount_delete_selection(&server, &["P-1", "P-2", "P-3", "P-4", "P-5"], &[]).await;
        mount_delete_selection(&server, &["P-1", "P-2"], &[]).await;
        refuse_deletes(&server).await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(true, false);
        params.keys = vec![];
        params.jql = Some("project = P".to_string());
        params.expected_issue_count = Some(3);
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("now matches 5 issues with 0 sub-tasks, 5 in all, not the 3 expected"),
            "{err}"
        );
        // A key list is checked too when a count is given.
        params.jql = None;
        params.keys = keys(&["P-1", "P-2"]);
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not the 3 expected"), "{err}");
    }

    #[tokio::test]
    async fn a_delete_by_jql_with_the_expected_count_submits_the_keys_it_matched() {
        let server = MockServer::start().await;
        mount_search(&server, 3).await;
        mount_delete_selection(&server, &["P-1", "P-2", "P-3"], &[]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "P-2", "P-3"],
                "sendBulkNotification": true,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(true, false);
        params.keys = vec![];
        params.jql = Some("project = P".to_string());
        params.send_notification = None;
        params.expected_issue_count = Some(3);
        let yaml = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "operation: delete\nissue_count: 3\nsubtask_count: 0\ntask_id: '77'\n"
        );
    }

    /// An issue named by two keys, an old one and the current one, counts
    /// once, in the dry run and in the confirmed call's check of
    /// `expected_issue_count`, and is sent once, under its current key
    /// (rust-works/jiraiya#711). The caller is told.
    #[tokio::test]
    async fn an_issue_named_twice_counts_once() {
        let server = MockServer::start().await;
        // Jira returns the issue once, under the key it has now.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["OLD-1", "P-1"],
                "fields": ["summary"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "1", "key": "P-1", "fields": {}}],
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        // Asked again for the name left out, then for it alone: one name, so
        // one request.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["OLD-1"],
                "fields": ["summary"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "1", "key": "P-1", "fields": {}}],
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_delete_read(
            &server,
            &["P-1"],
            vec![issue_with_subtasks("1", "P-1", &[])],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(false, true);
        params.keys = keys(&["OLD-1", "P-1"]);
        let (yaml, warnings) = Box::pin(crate::atlassian::warnings::collect(bulk_delete_yaml(
            &client,
            &params,
            Wait::default(),
        )))
        .await;
        let yaml = yaml.unwrap();
        assert!(
            yaml.contains("outcome: 1 issue (P-1), which has no sub-tasks would be deleted"),
            "{yaml}"
        );
        assert!(yaml.contains("\nissue_count: 1\n"), "{yaml}");
        assert!(!yaml.contains("OLD-1"), "{yaml}");
        assert_eq!(
            warnings,
            [
                "OLD-1 is now P-1: the issue has moved, and is taken under its current key",
                "OLD-1 and P-1 name the same issue, which is taken once",
            ]
        );

        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(crate::test_support::NamesRead)
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{"id": "1", "key": "P-1", "fields": {}}],
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_delete_read(
            &server,
            &["P-1"],
            vec![issue_with_subtasks("1", "P-1", &[])],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        params.dry_run = false;
        params.confirm = true;
        params.expected_issue_count = Some(1);
        let yaml = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert!(yaml.contains("issue_count: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn the_expected_count_includes_the_subtasks() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(true, false);
        // Two keys, but a sub-task goes with them: a count of the keys alone
        // deletes nothing.
        params.expected_issue_count = Some(2);
        mount_delete_selection(&server, &["P-1", "P-2"], &["P-3"]).await;
        let err = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("now matches 2 issues with 1 sub-task, 3 in all, not the 2 expected"),
            "{err}"
        );
        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_delete_selection(&server, &["P-1", "P-2"], &["P-3"]).await;
        params.expected_issue_count = Some(3);
        let yaml = bulk_delete_yaml(&client, &params, Wait::default())
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "operation: delete\nissue_count: 3\nsubtask_count: 1\ntask_id: '77'\n"
        );
    }

    #[tokio::test]
    async fn delete_sends_nothing_when_the_subtask_read_fails() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        refuse_deletes(&server).await;
        let client = mock_client(&server.uri());
        let err = bulk_delete_yaml(&client, &delete_params(true, false), Wait::default())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("sub-tasks"), "{err:#}");
    }

    /// A confirmed delete reports the sub-tasks that go with the issues, while
    /// the task Jira reports when waited for counts the selected issues only
    /// (rust-works/jiraiya#397).
    #[tokio::test]
    async fn delete_submits_the_keys_and_waits() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/delete"))
            .and(body_json(serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "P-2"],
                "sendBulkNotification": false,
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_delete_selection(&server, &["P-1", "P-2"], &["P-3"]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "77", "status": "COMPLETE", "progressPercent": 100,
                "totalIssueCount": 2, "processedAccessibleIssues": [],
                "failedAccessibleIssues": {}, "invalidOrInaccessibleIssueCount": 0,
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut params = delete_params(true, false);
        params.wait = true;
        let yaml = bulk_delete_yaml(&client, &params, fast()).await.unwrap();
        assert_eq!(
            yaml,
            "operation: delete\n\
             issue_count: 3\n\
             subtask_count: 1\n\
             task_id: '77'\n\
             progress:\n  \
               task_id: '77'\n  \
               status: COMPLETE\n  \
               progress_percent: 100\n  \
               total_issue_count: 2\n  \
               invalid_or_inaccessible_issue_count: 0\n  \
               processed_issue_ids: []\n"
        );
    }

    /// The delete and status descriptions say that Jira's
    /// `total_issue_count` leaves out the sub-tasks a delete removes, so a
    /// caller comparing it with `issue_count` does not read a complete delete
    /// as partial (rust-works/jiraiya#397).
    #[test]
    fn delete_and_status_descriptions_explain_the_two_counts() {
        let server = JiraiyaServer::new();
        let description = |name: &str| {
            server
                .tool_router
                .get(name)
                .unwrap()
                .description
                .as_deref()
                .unwrap()
                .to_owned()
        };
        let delete = description("jira_bulk_delete");
        for text in [
            "Returns YAML {operation, issue_count, subtask_count, task_id}",
            "`issue_count` again counts the issues and their sub-tasks",
            "Jira's `progress.total_issue_count` counts the selected issues only and leaves \
             the sub-tasks out, so a complete delete normally reports it `subtask_count` lower.",
        ] {
            assert!(delete.contains(text), "{text:?} not in {delete:?}");
        }
        let status = description("jira_bulk_status");
        assert!(
            status.contains(
                "For a `jira_bulk_delete` task, `total_issue_count` is Jira's count of the \
                 selected issues only: it leaves out the sub-tasks deleted with them, which \
                 that call's `issue_count` includes."
            ),
            "{status:?}"
        );
    }

    #[tokio::test]
    async fn watch_and_unwatch_submit_the_keys() {
        let server = MockServer::start().await;
        for op in ["watch", "unwatch"] {
            Mock::given(method("POST"))
                .and(path(format!("/rest/api/3/bulk/issues/{op}")))
                .and(body_json(
                    serde_json::json!({"selectedIssueIdsOrKeys": ["P-1", "P-2"]}),
                ))
                .respond_with(
                    ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        mount_queue(&server, true).await;
        let client = mock_client(&server.uri());
        let yaml = bulk_watch_yaml(
            &client,
            BulkOperation::Watch,
            &watch_params(false, false),
            Wait::default(),
        )
        .await
        .unwrap();
        assert_eq!(yaml, "operation: watch\nissue_count: 2\ntask_id: '77'\n");
        let yaml = bulk_watch_yaml(
            &client,
            BulkOperation::Unwatch,
            &watch_params(false, true),
            fast(),
        )
        .await
        .unwrap();
        assert!(yaml.starts_with("operation: unwatch\n"), "{yaml}");
        assert!(
            yaml.contains("failure: Bulk task 77 completed, but failed"),
            "{yaml}"
        );
    }

    /// A watch request answered with task 77, and the task forever running.
    async fn mount_running_watch(server: &MockServer, submits: u64) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/watch"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(submits)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "77", "status": "RUNNING", "progressPercent": 10,
                "totalIssueCount": 2, "processedAccessibleIssues": [],
                "failedAccessibleIssues": {}, "invalidOrInaccessibleIssueCount": 0,
                "created": 1_795_993_223_295_i64,
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_cancelled_wait_returns_the_task_and_says_it_continues() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        mount_running_watch(&server, 1).await;
        let client = mock_client(&server.uri());
        let cancel = tokio_util::sync::CancellationToken::new();
        let wait = Wait {
            poll: Some((Duration::from_millis(5), Duration::from_secs(30))),
            call: TaskCall::with_token(cancel.clone()),
        };
        let params = watch_params(false, true);
        let started = std::time::Instant::now();
        let (yaml, ()) = tokio::join!(
            bulk_watch_yaml(&client, BulkOperation::Watch, &params, wait),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            }
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            yaml.unwrap(),
            "operation: watch\nissue_count: 2\ntask_id: '77'\nfailure: 'The request was \
             cancelled, so jiraiya stopped waiting for the task. The task continues on Jira: \
             check it with `jira_bulk_status` and the `task_id`.'\n"
        );
    }

    #[tokio::test]
    async fn a_call_cancelled_before_it_submits_submits_nothing() {
        let server = MockServer::start().await;
        mount_running_watch(&server, 0).await;
        let client = mock_client(&server.uri());
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let wait = Wait {
            poll: None,
            call: TaskCall::with_token(cancel),
        };
        let err = bulk_watch_yaml(
            &client,
            BulkOperation::Watch,
            &watch_params(false, false),
            wait,
        )
        .await
        .unwrap_err();
        let err = tool_error_or_cancelled(err);
        assert!(crate::mcp::cancel::is_cancelled_error(&err), "{err:?}");
        assert_eq!(
            err.data,
            Some(serde_json::json!(
                "The request was cancelled before anything was submitted"
            ))
        );
    }

    /// rust-works/jiraiya#710: with an OAuth login, the token may be
    /// refreshed after the check for a cancel and before the submit. A bulk
    /// delete cannot be undone, so a cancel that arrives then still submits
    /// nothing.
    #[tokio::test]
    async fn a_bulk_delete_cancelled_during_a_token_refresh_is_not_submitted() {
        // A token with 5 seconds to live is refreshed before it is sent.
        let (site, client) = OAuthSite::start(5).await;
        Mock::given(method("POST"))
            .and(path(gateway_path("jira", "/rest/api/3/bulk/issues/delete")))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&site.server)
            .await;
        let cancel = tokio_util::sync::CancellationToken::new();
        site.cancel_during_refresh(&cancel).await;
        let call = TaskCall::with_token(cancel);
        let wait = Wait {
            poll: None,
            call: call.clone(),
        };

        let result = with_task_call(
            call,
            submit_yaml(
                &client,
                BulkOperation::Delete,
                serde_json::json!({"selectedIssueIdsOrKeys": ["P-1"]}),
                1,
                Some(0),
                false,
                wait,
            ),
        )
        .await;

        assert_eq!(site.writes().await, [""; 0]);
        assert_eq!(
            tool_error_or_cancelled(result.unwrap_err()).data,
            Some(serde_json::json!(
                "The request was cancelled before anything was submitted"
            ))
        );
    }

    #[tokio::test]
    async fn watch_dry_run_returns_the_request() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        let client = mock_client(&server.uri());
        let yaml = bulk_watch_yaml(
            &client,
            BulkOperation::Unwatch,
            &watch_params(true, false),
            Wait::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: '2 issues would be unwatched: P-1, P-2.'\nissue_count: 2\n\
             method: POST\npath: /rest/api/3/bulk/issues/unwatch\nbody:\n  \
             selectedIssueIdsOrKeys:\n  - P-1\n  - P-2\n"
        );
        let yaml = bulk_watch_yaml(
            &client,
            BulkOperation::Watch,
            &watch_params(true, false),
            Wait::default(),
        )
        .await
        .unwrap();
        assert!(
            yaml.contains("outcome: '2 issues would be watched: P-1, P-2.'"),
            "{yaml}"
        );
    }

    #[test]
    fn delete_watch_and_unwatch_are_annotated() {
        let server = JiraiyaServer::new();
        let hints = |name: &str| {
            let tool = server.tool_router.get(name).unwrap();
            let a = tool.annotations.clone().unwrap();
            (
                a.read_only_hint,
                a.destructive_hint,
                a.idempotent_hint,
                a.open_world_hint,
            )
        };
        let (f, t) = (Some(false), Some(true));
        // As `jira_delete`, `jira_watcher_add` and `jira_watcher_remove` are:
        // a delete or a removal is destructive, and repeating it changes
        // nothing more.
        assert_eq!(hints("jira_bulk_delete"), (f, t, t, t));
        assert_eq!(hints("jira_bulk_watch"), (f, f, t, t));
        assert_eq!(hints("jira_bulk_unwatch"), (f, t, t, t));
    }

    #[test]
    fn wait_policy_maps_the_flag() {
        assert_eq!(wait_policy(false).poll, None);
        assert_eq!(
            wait_policy(true).poll,
            Some((WAIT_INTERVAL, MCP_WAIT_TIMEOUT))
        );
    }

    #[tokio::test]
    async fn handlers_refuse_without_confirm() {
        let server = JiraiyaServer::new();
        let err = server
            .jira_move(Parameters(move_params(false, false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("Refusing to move issues"), "{err:?}");
        let err = server
            .jira_bulk_transition(Parameters(BulkTransitionParams {
                keys: keys(&["P-1"]),
                jql: None,
                transition: "Done".to_string(),
                send_notification: None,
                wait: false,
                dry_run: false,
                confirm: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Refusing to transition"), "{err:?}");
        let err = server
            .jira_bulk_edit(Parameters(BulkEditParams {
                keys: keys(&["P-1"]),
                jql: None,
                edits: Some(serde_json::json!({})),
                set_fields: BTreeMap::new(),
                add_fields: BTreeMap::new(),
                remove_fields: BTreeMap::new(),
                actions: None,
                send_notification: None,
                wait: false,
                dry_run: false,
                confirm: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Refusing to edit"), "{err:?}");
        let err = server
            .jira_bulk_delete(Parameters(delete_params(false, false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("Refusing to delete"), "{err:?}");
    }

    #[tokio::test]
    async fn handlers_run_through_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let mock = MockServer::start().await;
        mount_project(&mock).await;
        mount_queue(&mock, false).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{"issues": ["P-1"], "transitions": [
                    {"transitionId": 41, "transitionName": "Done"}]}],
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": []})),
            )
            .mount(&mock)
            .await;
        mount_delete_selection(&mock, &["P-1", "P-2"], &[]).await;
        mount_parents(&mock, vec![parent("P-1", "P", &[])]).await;
        let _env = AtlassianEnvGuard::new(&mock.uri(), "u@t.com", "tok");
        let server = JiraiyaServer::new();
        let fields = || BulkFieldsParams {
            keys: keys(&["P-1"]),
            jql: None,
            search: None,
        };
        server
            .jira_move(Parameters(move_params(false, true)))
            .await
            .unwrap();
        server
            .jira_bulk_transition(Parameters(BulkTransitionParams {
                keys: keys(&["P-1"]),
                jql: None,
                transition: "Done".to_string(),
                send_notification: None,
                wait: false,
                dry_run: true,
                confirm: false,
            }))
            .await
            .unwrap();
        server
            .jira_bulk_transition_list(Parameters(BulkTransitionListParams {
                keys: keys(&["P-1"]),
                jql: None,
            }))
            .await
            .unwrap();
        server
            .jira_bulk_edit(Parameters(BulkEditParams {
                keys: keys(&["P-1"]),
                jql: None,
                edits: Some(serde_json::json!({"priority": {"priorityId": "2"}})),
                set_fields: BTreeMap::new(),
                add_fields: BTreeMap::new(),
                remove_fields: BTreeMap::new(),
                actions: None,
                send_notification: None,
                wait: false,
                dry_run: true,
                confirm: false,
            }))
            .await
            .unwrap();
        server.jira_bulk_fields(Parameters(fields())).await.unwrap();
        server
            .jira_bulk_status(Parameters(BulkStatusParams {
                task_id: "77".to_string(),
            }))
            .await
            .unwrap();
        server
            .jira_bulk_delete(Parameters(delete_params(false, true)))
            .await
            .unwrap();
        server
            .jira_bulk_watch(Parameters(watch_params(true, false)))
            .await
            .unwrap();
        server
            .jira_bulk_unwatch(Parameters(watch_params(true, false)))
            .await
            .unwrap();
    }

    // ── max_response_bytes (rust-works/jiraiya#568) ──

    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

    /// A site whose watch task 77 changed issues 1 and 2 and failed on 3.
    /// Credentials point at it while the guard lives.
    async fn watched_site() -> (
        MockServer,
        crate::atlassian::auth::test_util::EnvGuard,
        tempfile::TempDir,
    ) {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/watch"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "77", "status": "COMPLETE", "progressPercent": 100,
                "totalIssueCount": 3, "processedAccessibleIssues": [1, 2],
                "failedAccessibleIssues": {"3": ["No permission"]},
                "invalidOrInaccessibleIssueCount": 0,
            })))
            .mount(&server)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (server, guard, home)
    }

    #[tokio::test]
    async fn a_submit_under_a_small_cap_keeps_the_task_and_what_it_changed() {
        let (_server, _guard, _home) = watched_site().await;
        let _cap = cap_responses_at(1);
        let result = JiraiyaServer::new()
            .jira_bulk_watch(Parameters(watch_params(false, true)))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&result),
            "operation: watch\n\
             issue_count: 2\n\
             task_id: '77'\n\
             failure: Bulk task 77 completed, but failed on 1 issue and skipped 0 issues that \
             were invalid or inaccessible\n\
             progress:\n  \
             task_id: '77'\n  \
             status: COMPLETE\n  \
             progress_percent: 100\n  \
             total_issue_count: 3\n  \
             invalid_or_inaccessible_issue_count: 0\n  \
             processed_issue_ids:\n  \
             - 1\n  \
             - 2\n\
             \n\n[output truncated]"
        );

        // Without a task to wait for, the whole answer is the record.
        let result = JiraiyaServer::new()
            .jira_bulk_watch(Parameters(watch_params(false, false)))
            .await
            .unwrap();
        assert_eq!(
            texts(&result),
            ["operation: watch\nissue_count: 2\ntask_id: '77'\n"]
        );
    }

    #[tokio::test]
    async fn reads_and_dry_runs_are_capped() {
        let (_server, _guard, _home) = watched_site().await;
        let _cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();
        let status = tools
            .jira_bulk_status(Parameters(BulkStatusParams {
                task_id: "77".to_string(),
            }))
            .await
            .unwrap();
        assert_eq!(cut_answer(&status), "t\n\n[output truncated]");
        let preview = tools
            .jira_bulk_watch(Parameters(watch_params(true, false)))
            .await
            .unwrap();
        assert_eq!(cut_answer(&preview), "d\n\n[output truncated]");
    }

    #[test]
    fn the_record_of_a_report_ends_where_its_failed_issues_start() {
        let record = "task_id: '77'\nprogress:\n  processed_issue_ids: []\n";
        let report = format!("{record}  failed_issues:\n    '3':\n    - No permission\n");
        assert_eq!(record_end(&report), record.len());
        assert_eq!(record_end(record), record.len());
        assert_eq!(record_end("task_id: '77'\n"), "task_id: '77'\n".len());
    }

    #[tokio::test]
    async fn edit_warns_of_the_archived_version_the_issues_keep() {
        // rust-works/jiraiya#754: in the dry run and the real run.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        for dry_run in [true, false] {
            let mut params = field_edit_params(&[("Fix versions", "")], &[]);
            params.dry_run = dry_run;

            let (yaml, warned) = Box::pin(crate::atlassian::warnings::collect(bulk_edit_yaml(
                &client,
                &params,
                Wait::default(),
            )))
            .await;

            yaml.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with("Fix versions keeps the archived version \"0.9\" (ID 10)"),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn edit_refuses_edits_that_add_an_archived_version() {
        // rust-works/jiraiya#760: in the dry run and the real run.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        let client = mock_client(&server.uri());

        for dry_run in [true, false] {
            let mut params = field_edit_params(&[], &[]);
            params.edits = Some(serde_json::json!({"multipleVersionPickerFields": [
                {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REPLACE",
                    "versions": [{"versionId": "10"}]}
            ]}));
            params.dry_run = dry_run;

            let result = Box::pin(bulk_edit_yaml(&client, &params, Wait::default())).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with("Cannot set field \"Fix versions\" (fixVersions)"),
                "{err}"
            );
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_that_give_a_component_the_project_lacks() {
        // rust-works/jiraiya#775: in the dry run and the real run.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/project/P/components"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "20", "name": "API"}])),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        for dry_run in [true, false] {
            let mut params = field_edit_params(&[], &[]);
            params.edits = Some(serde_json::json!({"multiselectComponents": {
                "fieldId": "components", "bulkEditMultiSelectFieldOption": "ADD",
                "components": [{"componentId": 99}]
            }}));
            params.dry_run = dry_run;

            let result = Box::pin(bulk_edit_yaml(&client, &params, Wait::default())).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("project P has no component with the ID 99"),
                "{err}"
            );
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn edit_refuses_edits_of_a_picker_or_an_archived_removal() {
        // rust-works/jiraiya#783, rust-works/jiraiya#784, rust-works/jiraiya#788:
        // in the dry run and the real run.
        let server = MockServer::start().await;
        crate::test_support::mount_bulk_archived_holder(&server).await;
        crate::test_support::mount_bulk_project_versions(&server).await;
        crate::test_support::mount_bulk_picker_and_unheld(&server).await;
        let client = mock_client(&server.uri());

        for (edits, refusal) in crate::test_support::refused_picker_and_removal_edits() {
            for dry_run in [true, false] {
                let mut params = field_edit_params(&[], &[]);
                params.edits = Some(edits.clone());
                params.dry_run = dry_run;

                let result = Box::pin(bulk_edit_yaml(&client, &params, Wait::default())).await;

                let err = result.unwrap_err().to_string();
                assert!(err.starts_with(refusal), "{err}");
            }
        }

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() != "/rest/api/3/bulk/issues/fields"),
            "{requests:?}"
        );
    }
}
