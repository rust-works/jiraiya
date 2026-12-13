//! Jira bulk operations: moving issues, bulk transitions, edits, deletes,
//! watches and unwatches, the asynchronous task they return, and the
//! sequential bulk create.
//!
//! The move, transition, edit, delete, watch and unwatch endpoints under
//! `/rest/api/3/bulk/issues/` each take up to [`MAX_BULK_ISSUES`] issues and
//! answer `201 {"taskId": …}`;
//! the work then runs in the background and `GET /rest/api/3/bulk/queue/{id}`
//! reports its progress ([`BulkTaskProgress`]).
//!
//! The request bodies are built by pure functions ([`move_request_body`],
//! [`transition_request_body`], [`edit_request_body`], [`delete_request_body`],
//! [`watch_request_body`]) so that a dry run can
//! show exactly what would be sent, and tests can assert it.
//!
//! Observed on a Cloud site, where it differs from the published schema:
//!
//! - The move mapping property is `targetToSourcesMapping`; the schema's
//!   `required` list names `targetToMultipleSourceMapping`, which the API
//!   rejects. Each mapping's issue list is `issueIdsOrKeys`, not the
//!   `issueIdOrKeys` its `required` list names.
//! - The task's `created`, `started` and `updated` are epoch milliseconds, not
//!   the declared `date-time` strings.
//!
//! [`run_bulk_create`] is not one of these endpoints: it creates issues and
//! links one request at a time. It lives here so the `jiraiya jira bulk create`
//! command and the `jira_bulk_create` MCP tool share it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf_validated::{body_to_validated_adf, AdfValidationError};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::{added_subtasks, listed_changes};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::atlassian::jira_bulk_read::field_of;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_types::JiraCreatedIssue;
use crate::atlassian::request_url::{path_segment, query_list, query_value};
use crate::atlassian::unconfirmed_create::{is_unconfirmed, Create};
use crate::atlassian::warnings;
use crate::utils::terminal;

/// The most issues one bulk operation takes.
pub const MAX_BULK_ISSUES: usize = 1000;

/// How often [`wait_for_bulk_task`] polls by default.
pub const WAIT_INTERVAL: Duration = Duration::from_secs(1);

/// How long [`wait_for_bulk_task`] waits by default before giving up.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(600);

/// The most result pages a cursor-paged discovery request follows, a guard
/// against a cursor that never ends.
const MAX_PAGES: usize = 100;

// ── selecting issues ───────────────────────────────────────────────────────

/// Resolves the issues a bulk operation acts on: the `keys` given, or the
/// issues `jql` matches (exactly one of the two).
///
/// Keys are trimmed, blanks dropped and duplicates (in any case) removed,
/// keeping the first occurrence's position. They are then read, so that each
/// issue is selected once, under its current key: one named twice, as by its
/// key and its ID, is taken once, and an ID, a key in another case and a moved
/// issue's old key are replaced by the key. A name dropped, and an old key
/// replaced, are reported as warnings. A query's search returns each issue
/// once, under its key.
///
/// # Errors
///
/// When both or neither are given, when the query matches nothing, when the
/// selection exceeds [`MAX_BULK_ISSUES`], or when reading the keys fails.
pub async fn resolve_issue_selection(
    client: &AtlassianClient,
    keys: &[String],
    jql: Option<&str>,
) -> Result<Vec<String>> {
    // The JQL search below works on Server and Data Center, but every bulk
    // operation calls a `/rest/api/3/bulk` endpoint they do not serve. Refusing
    // here, before the search, also refuses a dry run.
    client.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
    let keys = dedup_keys(keys);
    let jql = jql.map(str::trim).filter(|q| !q.is_empty());
    let selected = match (keys.is_empty(), jql) {
        (false, Some(_)) => bail!("Pass issue keys or a JQL query, not both"),
        (true, None) => bail!("Name the issues: pass one or more issue keys, or a JQL query"),
        (false, None) => {
            if keys.len() > MAX_BULK_ISSUES {
                bail!(
                    "{} issues were named; one bulk operation takes at most {MAX_BULK_ISSUES}",
                    keys.len()
                );
            }
            name_each_issue_once(client, keys).await?
        }
        (true, Some(query)) => {
            // One more than the limit, to tell "exactly 1,000" from "too many".
            let limit = u32::try_from(MAX_BULK_ISSUES + 1).unwrap_or(u32::MAX);
            let found = client.search_issues(query, limit, &[]).await?;
            if found.issues.is_empty() {
                bail!("The JQL query matched no issues: {query}");
            }
            if found.issues.len() > MAX_BULK_ISSUES {
                bail!(
                    "The JQL query matched more than {MAX_BULK_ISSUES} issues, the most one bulk \
                     operation takes; narrow the query"
                );
            }
            found.issues.into_iter().map(|issue| issue.key).collect()
        }
    };
    Ok(selected)
}

/// The issues `names` (keys or IDs) stand for, each once, in the order first
/// named, by their current keys as Jira spells them.
///
/// Jira refuses a bulk operation that names one issue twice, as by its key and
/// its ID, and its bulk move any other spelling of a key. Naming each by its
/// key also lets [`ensure_every_issue_grouped`] check an issue named by its
/// ID, and a preview name it. A name Jira returns no issue for is kept, for
/// the operation to refuse. A name dropped, and a key replaced by another, are
/// reported as warnings ([`warnings::report`]).
async fn name_each_issue_once(client: &AtlassianClient, names: Vec<String>) -> Result<Vec<String>> {
    let read = client
        .read_named_issues(&names)
        .await
        .context("Failed to read the issues named")?;
    // The name each issue is selected under was first given as, by its ID.
    let mut first: HashMap<String, String> = HashMap::new();
    let mut selected = Vec::with_capacity(names.len());
    for (name, issue) in names.into_iter().zip(read) {
        let Some(issue) = issue else {
            selected.push(name);
            continue;
        };
        if let Some(earlier) = first.get(&issue.id) {
            warnings::report(format!(
                "{earlier} and {name} name the same issue, which is taken once"
            ));
            continue;
        }
        if name != issue.id && !issue.key.eq_ignore_ascii_case(&name) {
            warnings::report(format!(
                "{name} is now {}: the issue has moved, and is taken under its current key",
                issue.key
            ));
        }
        first.insert(issue.id, name);
        selected.push(issue.key);
    }
    Ok(selected)
}

/// Trims `keys`, drops blanks and removes duplicates, keeping order.
/// Jira keys are case-insensitive, so `proj-1` and `PROJ-1` are one issue.
fn dedup_keys(keys: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.iter()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty() && seen.insert(k.to_ascii_uppercase()))
        .map(str::to_string)
        .collect()
}

/// Names up to ten of `keys` for a prompt or summary, with a count of the rest:
/// `PROJ-1, PROJ-2 and 3 more`.
#[must_use]
pub fn describe_keys(keys: &[String]) -> String {
    const SHOWN: usize = 10;
    let shown = keys
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if keys.len() > SHOWN {
        format!("{shown} and {} more", keys.len() - SHOWN)
    } else {
        shown
    }
}

/// `1 issue` or `N issues`.
#[must_use]
pub fn issue_count(n: usize) -> String {
    if n == 1 {
        "1 issue".to_string()
    } else {
        format!("{n} issues")
    }
}

// ── the asynchronous operations ────────────────────────────────────────────

/// One of the bulk operations that run as a background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkOperation {
    /// `POST /rest/api/3/bulk/issues/move`.
    Move,
    /// `POST /rest/api/3/bulk/issues/transition`.
    Transition,
    /// `POST /rest/api/3/bulk/issues/fields`.
    Edit,
    /// `POST /rest/api/3/bulk/issues/delete`. Permanent.
    Delete,
    /// `POST /rest/api/3/bulk/issues/watch`: the caller watches the issues.
    Watch,
    /// `POST /rest/api/3/bulk/issues/unwatch`: the caller stops watching them.
    Unwatch,
}

impl BulkOperation {
    /// The API path the operation is submitted to, relative to the instance.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Move => "/rest/api/3/bulk/issues/move",
            Self::Transition => "/rest/api/3/bulk/issues/transition",
            Self::Edit => "/rest/api/3/bulk/issues/fields",
            Self::Delete => "/rest/api/3/bulk/issues/delete",
            Self::Watch => "/rest/api/3/bulk/issues/watch",
            Self::Unwatch => "/rest/api/3/bulk/issues/unwatch",
        }
    }

    /// The operation's name in messages (`move`, `transition`, `edit`,
    /// `delete`, `watch`, `unwatch`).
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Transition => "transition",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Watch => "watch",
            Self::Unwatch => "unwatch",
        }
    }
}

/// What to say of a submit of `operation` with `body` that is not known to
/// have failed. No task ID came back and Jira lists no bulk tasks, so what
/// can be checked is the issues themselves.
fn unconfirmed_submit(operation: BulkOperation, body: &serde_json::Value) -> Create {
    let keys = submitted_keys(body);
    let of = if keys.is_empty() {
        String::new()
    } else {
        format!(" of {}", describe_keys(&keys))
    };
    let key = keys.first().map_or("KEY", String::as_str);
    let check = match operation {
        BulkOperation::Move => format!(
            "where each issue is now, such as with `jira read {key}` (MCP: `jira_read`), \
             which reads a moved issue by its old key too"
        ),
        BulkOperation::Transition => {
            format!("each issue's status, such as with `jira read {key}` (MCP: `jira_read`)")
        }
        BulkOperation::Edit => format!(
            "each issue's history, such as with `jira changelog {key} --limit 0` (MCP: \
             `jira_changelog` with `limit: 0`)"
        ),
        BulkOperation::Delete => format!(
            "whether each issue is still there, such as with `jira read {key}` (MCP: \
             `jira_read`)"
        ),
        BulkOperation::Watch | BulkOperation::Unwatch => format!(
            "each issue's watchers, such as with `jira watcher list {key}` (MCP: \
             `jira_watcher_list`)"
        ),
    };
    Create::new(
        format!("The bulk {}{of} may have been submitted", operation.noun()),
        format!("{check}. Jira runs a bulk operation in the background, so allow it time"),
    )
}

/// The issues a bulk operation's request `body` names, wherever its
/// operation puts them.
fn submitted_keys(body: &serde_json::Value) -> Vec<String> {
    let transitions = body["bulkTransitionInputs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|input| &input["selectedIssueIdsOrKeys"]);
    let moves = body["targetToSourcesMapping"]
        .as_object()
        .into_iter()
        .flat_map(serde_json::Map::values)
        .map(|sources| &sources["issueIdsOrKeys"]);
    std::iter::once(&body["selectedIssueIdsOrKeys"])
        .chain(transitions)
        .chain(moves)
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect()
}

/// The task a submitted bulk operation runs as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkTaskSubmitted {
    /// The task ID, for [`AtlassianClient::bulk_task_progress`].
    #[serde(rename(deserialize = "taskId"))]
    pub task_id: String,
}

/// The progress, or the result, of a bulk task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkTaskProgress {
    /// The task ID.
    pub task_id: String,
    /// `ENQUEUED`, `RUNNING`, `COMPLETE`, `FAILED`, `CANCEL_REQUESTED`,
    /// `CANCELLED` or `DEAD`.
    pub status: String,
    /// Progress as a percentage.
    pub progress_percent: u64,
    /// How many issues the operation was attempted on. For a bulk delete,
    /// the selected issues only: Jira leaves out the sub-tasks it deletes
    /// with them (rust-works/jiraiya#325).
    pub total_issue_count: u64,
    /// Issues that were invalid or that the user cannot view.
    pub invalid_or_inaccessible_issue_count: u64,
    /// When the task was submitted, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// When the task started, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    /// When the progress was last updated, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// IDs of the issues the operation succeeded on (that the user can view).
    pub processed_issue_ids: Vec<u64>,
    /// Issue ID to the reasons the operation failed on it (for issues the
    /// user can view). Keep it last: it is the unbounded part, and the MCP
    /// response cap cuts the end of an answer.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub failed_issues: BTreeMap<String, Vec<String>>,
}

impl BulkTaskProgress {
    /// Whether the task has stopped running, successfully or not.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status.as_str(),
            "COMPLETE" | "FAILED" | "CANCELLED" | "DEAD"
        )
    }

    /// Why a finished task did not fully succeed, or `None` when it completed
    /// on every issue.
    #[must_use]
    pub fn failure(&self) -> Option<String> {
        if self.status != "COMPLETE" {
            return Some(format!(
                "Bulk task {} ended with status {}",
                self.task_id, self.status
            ));
        }
        let failed = self.failed_issues.len();
        let invalid = self.invalid_or_inaccessible_issue_count;
        if failed == 0 && invalid == 0 {
            return None;
        }
        Some(format!(
            "Bulk task {} completed, but failed on {} and skipped {} that {} invalid or \
             inaccessible",
            self.task_id,
            issue_count(failed),
            issue_count(usize::try_from(invalid).unwrap_or(usize::MAX)),
            if invalid == 1 { "was" } else { "were" },
        ))
    }
}

/// `GET /rest/api/3/bulk/queue/{taskId}` as sent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkTaskProgressRaw {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    progress_percent: Option<u64>,
    #[serde(default)]
    total_issue_count: Option<u64>,
    #[serde(default)]
    processed_accessible_issues: Vec<u64>,
    #[serde(default)]
    failed_accessible_issues: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    invalid_or_inaccessible_issue_count: Option<u64>,
    #[serde(default)]
    created: Option<serde_json::Value>,
    #[serde(default)]
    started: Option<serde_json::Value>,
    #[serde(default)]
    updated: Option<serde_json::Value>,
}

/// Renders a task timestamp: epoch milliseconds (what the API sends) become
/// RFC 3339; a string (what the schema declares) is kept as it is.
fn task_timestamp(value: Option<serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::Number(n) => {
            let millis = n.as_i64()?;
            jiff::Timestamp::from_millisecond(millis)
                .ok()
                .map(crate::utils::time::rfc3339)
        }
        serde_json::Value::String(s) => Some(s),
        _ => None,
    }
}

/// Polls `task_id` every `interval` until it finishes, or fails once `timeout`
/// has passed.
///
/// # Errors
///
/// When a request fails, or the task is still running after `timeout`.
pub async fn wait_for_bulk_task(
    client: &AtlassianClient,
    task_id: &str,
    interval: Duration,
    timeout: Duration,
) -> Result<BulkTaskProgress> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let progress = client.bulk_task_progress(task_id).await?;
        if progress.is_finished() {
            return Ok(progress);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "Bulk task {task_id} has not finished after {} s (status {}, {}%); check it later \
                 with `jiraiya jira bulk status {task_id}` (MCP: `jira_bulk_status`)",
                timeout.as_secs(),
                progress.status,
                progress.progress_percent
            );
        }
        tokio::time::sleep(interval).await;
    }
}

// ── move ───────────────────────────────────────────────────────────────────

/// An issue type a project offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectIssueType {
    /// Issue type ID.
    pub id: String,
    /// Issue type name.
    pub name: String,
    /// Whether it is a subtask type.
    #[serde(default)]
    pub subtask: bool,
    /// Where it sits in the hierarchy: `-1` for a subtask type, `0` for a
    /// task or story, `1` and up for an epic and above.
    #[serde(
        default,
        rename(deserialize = "hierarchyLevel"),
        skip_serializing_if = "Option::is_none"
    )]
    pub hierarchy_level: Option<i32>,
}

/// `GET /rest/api/3/project/{key}`, the part that lists issue types.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectIssueTypesRaw {
    #[serde(default)]
    issue_types: Vec<ProjectIssueType>,
}

/// Picks the issue type `target` names, by exact ID or case-insensitive name.
///
/// # Errors
///
/// When nothing matches, or a name matches more than one type; the message
/// lists the project's issue types.
pub fn resolve_issue_type<'a>(
    project: &str,
    target: &str,
    types: &'a [ProjectIssueType],
) -> Result<&'a ProjectIssueType> {
    if let Some(t) = types.iter().find(|t| t.id == target) {
        return Ok(t);
    }
    let matches: Vec<_> = types
        .iter()
        .filter(|t| t.name.eq_ignore_ascii_case(target))
        .collect();
    let available = || {
        types
            .iter()
            .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match matches.as_slice() {
        [only] => Ok(only),
        [] => bail!(
            "Project {project} has no issue type \"{target}\". Its issue types: {}",
            if types.is_empty() {
                "none".to_string()
            } else {
                available()
            }
        ),
        _ => bail!(
            "More than one issue type in project {project} is called \"{target}\"; pass its ID. \
             Its issue types: {}",
            available()
        ),
    }
}

/// Checks that a move to a subtask type names the parent the subtasks go
/// under, which Jira would otherwise reject only after the confirmation.
///
/// # Errors
///
/// When `issue_type` is a subtask type and `parent` is `None`.
pub fn check_move_parent(issue_type: &ProjectIssueType, parent: Option<&str>) -> Result<()> {
    if issue_type.subtask && parent.is_none() {
        bail!(
            "\"{}\" is a subtask type: name the parent the issues move under",
            issue_type.name
        );
    }
    Ok(())
}

/// Explicit choices for a move, where Jira would otherwise infer them. An
/// empty map leaves that inference on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveMappings {
    /// Destination status ID to the IDs of the current statuses that go to
    /// it (`targetStatus`).
    pub statuses: BTreeMap<String, Vec<String>>,
    /// Field ID to its `{retain, type, value}` (`targetMandatoryFields`).
    pub fields: BTreeMap<String, serde_json::Value>,
    /// Where the sub-tasks that leave their project with the issues go, when
    /// the caller chooses.
    pub subtasks: Option<SubtaskMapping>,
}

/// The sub-tasks of the issues being moved, mapped by name rather than left to
/// Jira (rust-works/jiraiya#658, rust-works/jiraiya#742).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtaskMapping {
    /// The ID of the destination subtask type.
    pub issue_type_id: String,
    /// The keys of the sub-tasks.
    pub keys: Vec<String>,
    /// Destination status ID to the IDs of the sub-tasks' current statuses
    /// that go to it, as [`MoveMappings::statuses`].
    pub statuses: BTreeMap<String, Vec<String>>,
    /// Field ID to its `{retain, type, value}`, as [`MoveMappings::fields`].
    pub fields: BTreeMap<String, serde_json::Value>,
}

/// The body of `POST /rest/api/3/bulk/issues/move`: every issue in `keys` to
/// `project` and `issue_type_id`, under `parent` when given.
///
/// Without `mappings` the `infer*Defaults` flags are all `true`: field values
/// are kept, statuses the target workflow lacks go to its initial status, and
/// subtasks follow their parent with the target's default subtask type. Status
/// mappings turn `inferStatusDefaults` off and are sent as `targetStatus`;
/// field mappings turn `inferFieldDefaults` off and are sent as
/// `targetMandatoryFields`. A [`SubtaskMapping`] turns
/// `inferSubtaskTypeDefault` off, since Jira takes no mapping of a subtask it
/// moves by itself, and is sent as an entry of its own,
/// `<project>,<subtaskTypeId>`, which names no parent so that each subtask
/// keeps its own or, when the issues become sub-tasks, goes under their new
/// parent beside them. It carries its own status and field mappings. The
/// parent is sent in upper case.
///
/// # Errors
///
/// When the project, type or parent contains a comma, which would corrupt the
/// `<project>,<issueTypeId>[,<parent>]` mapping key.
pub fn move_request_body(
    keys: &[String],
    project: &str,
    issue_type_id: &str,
    parent: Option<&str>,
    mappings: &MoveMappings,
    notify: bool,
) -> Result<serde_json::Value> {
    for (what, value) in [
        ("project", Some(project)),
        ("issue type ID", Some(issue_type_id)),
        ("parent", parent),
    ] {
        if value.is_some_and(|v| v.contains(',')) {
            bail!("Invalid {what} {value:?}: it must not contain a comma");
        }
    }
    let mut target = format!("{project},{issue_type_id}");
    if let Some(parent) = parent {
        target.push(',');
        // Jira's bulk move refuses a parent key in lower case.
        target.push_str(&parent.to_ascii_uppercase());
    }
    let infer_subtasks = mappings.subtasks.is_none();
    let sources = move_sources(keys, &mappings.statuses, &mappings.fields, infer_subtasks);
    let mut mapping = serde_json::Map::new();
    mapping.insert(target, sources);
    if let Some(subtasks) = &mappings.subtasks {
        mapping.insert(
            format!("{project},{}", subtasks.issue_type_id),
            move_sources(
                &subtasks.keys,
                &subtasks.statuses,
                &subtasks.fields,
                infer_subtasks,
            ),
        );
    }
    Ok(serde_json::json!({
        "sendBulkNotification": notify,
        "targetToSourcesMapping": mapping,
    }))
}

/// One entry of a move's `targetToSourcesMapping`: the issues `keys`, given the
/// status mappings `statuses` and the values `fields`; what neither maps is left
/// to Jira.
fn move_sources(
    keys: &[String],
    statuses: &BTreeMap<String, Vec<String>>,
    fields: &BTreeMap<String, serde_json::Value>,
    infer_subtasks: bool,
) -> serde_json::Value {
    let mut sources = serde_json::json!({
        "inferClassificationDefaults": true,
        "inferFieldDefaults": fields.is_empty(),
        "inferStatusDefaults": statuses.is_empty(),
        "inferSubtaskTypeDefault": infer_subtasks,
        "issueIdsOrKeys": keys,
    });
    if !statuses.is_empty() {
        sources["targetStatus"] = serde_json::json!([{"statuses": statuses}]);
    }
    if !fields.is_empty() {
        sources["targetMandatoryFields"] = serde_json::json!([{"fields": fields}]);
    }
    sources
}

// ── transition ─────────────────────────────────────────────────────────────

/// Issues that share a workflow, and the transitions they can all take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkTransitionGroup {
    /// The issue keys in this workflow.
    pub issues: Vec<String>,
    /// Transitions common to these issues that need no field input.
    pub transitions: Vec<BulkTransitionOption>,
    /// Whether the workflow has transitions left out of `transitions`
    /// (because they need field input or not every issue can take them).
    pub filtered: bool,
}

/// A transition available to a [`BulkTransitionGroup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkTransitionOption {
    /// Transition ID.
    pub id: String,
    /// Transition name.
    pub name: String,
    /// The status it leads to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_status: Option<String>,
}

/// `GET /rest/api/3/bulk/issues/transition` as sent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkTransitionsRaw {
    #[serde(default)]
    available_transitions: Vec<BulkTransitionGroupRaw>,
    #[serde(default)]
    starting_after: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkTransitionGroupRaw {
    #[serde(default)]
    issues: Vec<String>,
    #[serde(default)]
    transitions: Vec<BulkTransitionRaw>,
    #[serde(default)]
    is_transitions_filtered: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkTransitionRaw {
    transition_id: serde_json::Value,
    #[serde(default)]
    transition_name: String,
    #[serde(default)]
    to: Option<BulkTransitionToRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkTransitionToRaw {
    #[serde(default)]
    status_name: Option<String>,
}

/// An ID the API sends as a number or a string, as a string.
fn id_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// One `bulkTransitionInputs` entry: the issues of one workflow and the
/// transition they take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedTransition {
    /// Transition ID.
    pub transition_id: String,
    /// Transition name.
    pub transition_name: String,
    /// The issues that take it.
    pub issues: Vec<String>,
}

/// Checks that Jira grouped every selected issue.
///
/// An issue left out of every workflow group (it does not exist, or the user
/// cannot transition it) would otherwise be skipped without a word. Numeric
/// issue IDs are not checked, since the groups name issues by key.
///
/// # Errors
///
/// Naming the issues no group contains.
pub fn ensure_every_issue_grouped(keys: &[String], groups: &[BulkTransitionGroup]) -> Result<()> {
    let grouped: HashSet<String> = groups
        .iter()
        .flat_map(|g| g.issues.iter().map(|k| k.to_ascii_uppercase()))
        .collect();
    let missing: Vec<String> = keys
        .iter()
        .filter(|k| !k.chars().all(|c| c.is_ascii_digit()))
        .filter(|k| !grouped.contains(&k.to_ascii_uppercase()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    bail!(
        "Jira offers no bulk transition for {} ({}): the issues do not exist, or you cannot \
         transition them. Leave them out and try again",
        issue_count(missing.len()),
        describe_keys(&missing)
    )
}

/// Resolves `target` (a transition name, any case, or ID) in each workflow
/// group, so one request can transition issues in different workflows.
///
/// # Errors
///
/// When a group has no matching transition, or a name matches more than one
/// of a group's transitions; the message lists what each such group offers.
pub fn plan_bulk_transition(
    target: &str,
    groups: &[BulkTransitionGroup],
) -> Result<Vec<PlannedTransition>> {
    let mut planned = Vec::new();
    let mut problems = Vec::new();
    for group in groups.iter().filter(|g| !g.issues.is_empty()) {
        let by_id = group.transitions.iter().find(|t| t.id == target);
        let by_name: Vec<_> = group
            .transitions
            .iter()
            .filter(|t| t.name.eq_ignore_ascii_case(target))
            .collect();
        let chosen = match (by_id, by_name.as_slice()) {
            (Some(t), _) => Some(t),
            (None, [t]) => Some(*t),
            _ => None,
        };
        if let Some(t) = chosen {
            planned.push(PlannedTransition {
                transition_id: t.id.clone(),
                transition_name: t.name.clone(),
                issues: group.issues.clone(),
            });
        } else {
            let available = group
                .transitions
                .iter()
                .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
                .collect::<Vec<_>>();
            let reason = if by_name.len() > 1 {
                "more than one transition has that name; pass its ID"
            } else {
                "no transition matches"
            };
            problems.push(format!(
                "{}: {reason}. Available: {}",
                describe_keys(&group.issues),
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ));
        }
    }
    if !problems.is_empty() {
        bail!(
            "Cannot transition every issue with \"{target}\" (bulk transitions offer only those \
             that need no field input):\n  {}",
            problems.join("\n  ")
        );
    }
    if planned.is_empty() {
        bail!("No transitions are available for the selected issues");
    }
    Ok(planned)
}

/// The body of `POST /rest/api/3/bulk/issues/transition`.
#[must_use]
pub fn transition_request_body(plan: &[PlannedTransition], notify: bool) -> serde_json::Value {
    let inputs: Vec<_> = plan
        .iter()
        .map(|p| {
            serde_json::json!({
                "selectedIssueIdsOrKeys": p.issues,
                "transitionId": p.transition_id,
            })
        })
        .collect();
    serde_json::json!({
        "sendBulkNotification": notify,
        "bulkTransitionInputs": inputs,
    })
}

// ── edit ───────────────────────────────────────────────────────────────────

/// A field that can be bulk edited for a set of issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkEditableField {
    /// Field ID, as `selectedActions` and `fieldId` take it.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The field's type.
    #[serde(rename = "type")]
    pub field_type: String,
    /// Whether the field is required.
    pub required: bool,
    /// For a multi-value field, the edits it takes (`ADD`, `REMOVE`,
    /// `REPLACE`, `REMOVE_ALL`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub multi_select_options: Vec<String>,
    /// Why the field cannot be edited for these issues, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// The values the field offers, when Jira lists them (priorities, issue
    /// types, select options).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<BulkFieldOption>,
}

/// A value a [`BulkEditableField`] offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkFieldOption {
    /// The ID a bulk edit sends.
    pub id: String,
    /// The option's name.
    pub name: String,
}

impl BulkFieldOption {
    /// Reads one of Jira's `fieldOptions`, whose shape depends on the field:
    /// `{id, priority}`, `{id, issueType}` and `{optionId, value}` have been
    /// seen. `None` for an entry with no ID.
    fn from_raw(raw: &serde_json::Value) -> Option<Self> {
        let first = |keys: &[&str]| {
            keys.iter()
                .filter_map(|k| raw.get(*k))
                .find(|v| v.is_string() || v.is_number())
                .map(id_string)
        };
        let id = first(&[
            "optionId",
            "id",
            "versionId",
            "componentId",
            "priorityId",
            "issueTypeId",
            "statusId",
        ])?;
        let name = first(&["value", "name", "priority", "issueType", "status"])
            .unwrap_or_else(|| id.clone());
        Some(Self { id, name })
    }
}

/// `GET /rest/api/3/bulk/issues/fields` as sent.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkEditFieldsRaw {
    #[serde(default)]
    fields: Vec<BulkEditFieldRaw>,
    #[serde(default)]
    starting_after: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkEditFieldRaw {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    field_type: String,
    #[serde(default)]
    is_required: bool,
    #[serde(default)]
    multi_select_field_options: Option<Vec<String>>,
    #[serde(default)]
    unavailable_message: Option<String>,
    #[serde(default)]
    field_options: Option<Vec<serde_json::Value>>,
}

impl From<BulkEditFieldRaw> for BulkEditableField {
    fn from(raw: BulkEditFieldRaw) -> Self {
        Self {
            id: raw.id,
            name: raw.name,
            field_type: raw.field_type,
            required: raw.is_required,
            multi_select_options: raw.multi_select_field_options.unwrap_or_default(),
            // The message carries `{0}…{1}` placeholders for markup.
            unavailable: raw
                .unavailable_message
                .map(|m| m.replace("{0}", "").replace("{1}", ""))
                .filter(|m| !m.is_empty()),
            options: raw
                .field_options
                .unwrap_or_default()
                .iter()
                .filter_map(BulkFieldOption::from_raw)
                .collect(),
        }
    }
}

/// The `selectedActions` that `edits` (an `editedFieldsInput` object) needs:
/// every `fieldId` in it, plus the field IDs of the entries that carry none.
///
/// # Errors
///
/// When `edits` is not a non-empty object, or an entry names no field.
pub fn derive_edit_actions(edits: &serde_json::Value) -> Result<Vec<String>> {
    let Some(entries) = edits.as_object() else {
        bail!("The edits must be a JSON object (the API's `editedFieldsInput`)");
    };
    if entries.is_empty() {
        bail!("The edits are empty: name at least one field to change");
    }
    let mut actions: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        if !actions.iter().any(|a| a == id) {
            actions.push(id.to_string());
        }
    };
    for (key, value) in entries {
        let fixed = match key.as_str() {
            "priority" => Some("priority"),
            "issueType" => Some("issuetype"),
            "status" => Some("status"),
            "originalEstimateField" => Some("timeoriginalestimate"),
            "timeTrackingField" => Some("timetracking"),
            _ => None,
        };
        if let Some(id) = fixed {
            push(id);
            continue;
        }
        let items: Vec<&serde_json::Value> = match value {
            serde_json::Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        let ids: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("fieldId").and_then(serde_json::Value::as_str))
            .collect();
        if ids.is_empty() {
            bail!(
                "Cannot tell which field `{key}` edits: it has no `fieldId`. Add one, or name the \
                 fields to edit (`--action` on the command line, `actions` in the MCP tool)"
            );
        }
        for id in ids {
            push(id);
        }
    }
    Ok(actions)
}

/// The body of `POST /rest/api/3/bulk/issues/fields`.
#[must_use]
pub fn edit_request_body(
    keys: &[String],
    edits: &serde_json::Value,
    actions: &[String],
    notify: bool,
) -> serde_json::Value {
    serde_json::json!({
        "editedFieldsInput": edits,
        "selectedActions": actions,
        "selectedIssueIdsOrKeys": keys,
        "sendBulkNotification": notify,
    })
}

// ── delete, watch and unwatch ──────────────────────────────────────────────

/// The body of `POST /rest/api/3/bulk/issues/delete`, which deletes every
/// issue in `keys` permanently.
#[must_use]
pub fn delete_request_body(keys: &[String], notify: bool) -> serde_json::Value {
    serde_json::json!({
        "selectedIssueIdsOrKeys": keys,
        "sendBulkNotification": notify,
    })
}

/// The body of `POST /rest/api/3/bulk/issues/watch` and `…/unwatch`, which
/// add or remove the caller's watch on every issue in `keys`. They send no
/// notification, so there is no flag for one.
#[must_use]
pub fn watch_request_body(keys: &[String]) -> serde_json::Value {
    serde_json::json!({ "selectedIssueIdsOrKeys": keys })
}

/// `1 sub-task` or `N sub-tasks`.
#[must_use]
pub fn subtask_count(n: usize) -> String {
    if n == 1 {
        "1 sub-task".to_string()
    } else {
        format!("{n} sub-tasks")
    }
}

/// Whether `err` is Jira's 404 for an issue that does not exist or that the
/// caller cannot see.
pub(crate) fn is_missing(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<crate::atlassian::error::AtlassianError>(),
        Some(crate::atlassian::error::AtlassianError::ApiRequestFailed { status: 404, .. })
    )
}

/// Describes what a bulk delete removes, naming up to ten of each kind.
///
/// `2 issues (PROJ-1, PROJ-2) and their 3 sub-tasks (PROJ-3, PROJ-4, PROJ-5)`,
/// or `2 issues (PROJ-1, PROJ-2), which have no sub-tasks`; for one issue, `its`
/// and `has`. `selected` is the selection's own phrase, e.g. `2 issues` or
/// `the 2 issues the JQL query matches`.
#[must_use]
pub fn describe_delete(selected: &str, keys: &[String], subtasks: &[String]) -> String {
    let issues = format!("{selected} ({})", describe_keys(keys));
    let one = keys.len() == 1;
    if subtasks.is_empty() {
        let have = if one { "has" } else { "have" };
        return format!("{issues}, which {have} no sub-tasks");
    }
    let their = if one { "its" } else { "their" };
    format!(
        "{issues} and {their} {} ({})",
        subtask_count(subtasks.len()),
        describe_keys(subtasks)
    )
}

// ── what a bulk delete removes ─────────────────────────────────────────────

/// An issue a bulk delete would remove, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkDeleteIssue {
    /// Its ID.
    pub id: String,
    /// Its key, as it is now.
    pub key: String,
    /// Its summary.
    pub summary: String,
}

impl BulkDeleteIssue {
    /// Whether `other` is a reading of the same issue: by ID, which a move
    /// leaves alone, or by key where an ID was not given.
    fn is(&self, other: &Self) -> bool {
        if self.id.is_empty() || other.id.is_empty() {
            self.key == other.key
        } else {
            self.id == other.id
        }
    }
}

/// The issues a bulk delete would remove, from
/// [`AtlassianClient::bulk_delete_read`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkDeleteRead {
    /// The selected issues, each once.
    pub selected: Vec<BulkDeleteIssue>,
    /// Their sub-tasks that were not selected themselves.
    pub subtasks: Vec<BulkDeleteIssue>,
}

impl BulkDeleteRead {
    /// The keys of [`Self::subtasks`].
    #[must_use]
    pub fn subtask_keys(&self) -> Vec<String> {
        self.subtasks.iter().map(|s| s.key.clone()).collect()
    }

    /// Checks these issues, which a question about deleting them was asked
    /// about, against `now`, read again after the answer. An issue that is
    /// only in this reading, such as a sub-task since made an issue of its
    /// own, is no difference: less is deleted.
    ///
    /// # Errors
    ///
    /// When an issue of `now` was not asked about, such as a sub-task added
    /// meanwhile, or has moved to another key or changed its summary: deleted
    /// issues cannot be restored (rust-works/jiraiya#727).
    pub fn ensure_unchanged(&self, now: &Self) -> Result<()> {
        let before = |issue: &BulkDeleteIssue| {
            self.selected
                .iter()
                .chain(&self.subtasks)
                .find(|was| was.is(issue))
        };
        let named =
            |issue: &BulkDeleteIssue| terminal::line(&format!("{} ({})", issue.key, issue.summary));
        let added: Vec<String> = now
            .subtasks
            .iter()
            .filter(|issue| before(issue).is_none())
            .map(named)
            .collect();
        let mut changes: Vec<String> = added_subtasks(&added).into_iter().collect();
        for issue in &now.selected {
            if before(issue).is_none() {
                changes.push(format!("{} was not among the issues", named(issue)));
            }
        }
        for issue in now.selected.iter().chain(&now.subtasks) {
            let Some(was) = before(issue) else {
                continue;
            };
            let key = terminal::line(&issue.key);
            if was.key != issue.key {
                changes.push(format!(
                    "{} moved, and is now {key}",
                    terminal::line(&was.key)
                ));
            }
            if was.summary != issue.summary {
                changes.push(format!(
                    "the summary of {key} changed (now {:?})",
                    issue.summary
                ));
            }
        }
        if !changes.is_empty() {
            bail!(
                "Nothing was deleted: while you were asked, {}. Deleted issues cannot be \
                 restored: look at the issues, then run the command again",
                listed_changes(&changes)
            );
        }
        Ok(())
    }
}

// ── client methods ─────────────────────────────────────────────────────────

impl AtlassianClient {
    /// Lists every issue type of a project, from `GET /rest/api/3/project/{key}`.
    ///
    /// Unlike [`Self::get_project_issue_types`], which lists only the types
    /// the caller may create, this is the project's whole issue type scheme.
    pub async fn get_project_all_issue_types(
        &self,
        project: &str,
    ) -> Result<Vec<ProjectIssueType>> {
        let url = self.jira_api_url(&format!(
            "project/{}",
            path_segment("project key", project)?
        ));
        let response = self.get_json(&url).await?;
        let raw: ProjectIssueTypesRaw = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA project response",
        )
        .await?;
        Ok(raw.issue_types)
    }

    /// Submits a bulk operation, returning its task ID.
    ///
    /// A bulk delete cannot be undone, so a cancelled one
    /// ([`interrupt::requested`]) is not submitted, also when the cancel
    /// arrives while an OAuth token is refreshed for it, and fails with
    /// [`Cancelled`] (rust-works/jiraiya#710).
    ///
    /// A failure that may have left the operation submitted says so.
    pub async fn submit_bulk_operation(
        &self,
        operation: BulkOperation,
        body: &serde_json::Value,
    ) -> Result<BulkTaskSubmitted> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let url = format!("{}{}", self.instance_url(), operation.path());
        let check = || -> Result<()> {
            if operation == BulkOperation::Delete && interrupt::requested() {
                return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
            }
            Ok(())
        };
        let unconfirmed = unconfirmed_submit(operation, body);
        let response = self
            .post_json_checked(&url, body, check)
            .await
            .map_err(|error| {
                unconfirmed.send_failed(
                    error.context(format!("Failed to send bulk {} request", operation.noun())),
                )
            })?;
        Self::parse_created(
            Self::ensure_created(response, &unconfirmed).await?,
            "Failed to parse JIRA bulk operation response",
            &unconfirmed,
        )
        .await
    }

    /// Lists the keys of the sub-tasks of `selected` (keys or IDs) that a bulk
    /// delete of them would also delete, for its dry run:
    /// [`Self::bulk_delete_read`], keys only.
    ///
    /// # Errors
    ///
    /// As [`Self::bulk_delete_read`].
    pub async fn bulk_delete_subtasks(
        &self,
        selected: &[String],
        by_query: bool,
    ) -> Result<Vec<String>> {
        Ok(self
            .bulk_delete_read(selected, by_query)
            .await?
            .subtask_keys())
    }

    /// Reads the issues `selected` (keys or IDs) and the sub-tasks that a bulk
    /// delete of them would also delete, for its prompt and dry run, and again
    /// after the answer ([`BulkDeleteRead::ensure_unchanged`]). `by_query`
    /// says that a JQL query selected them.
    ///
    /// The sub-tasks come from the `subtasks` field of each selected issue,
    /// read as it is now (`AtlassianClient::read_current_subtasks`): a JQL
    /// search reads an index that lags behind writes, and misses a sub-task
    /// just created (rust-works/jiraiya#692). Sub-tasks that are themselves in
    /// `selected` are left out, so they are not counted twice.
    ///
    /// # Errors
    ///
    /// When a read fails, or any of `selected` names no issue the caller can
    /// see, naming them (rust-works/jiraiya#490): it would be named as if it
    /// were to go, and its sub-tasks cannot be told. A query's search can
    /// still list an issue just deleted, which the refusal then says.
    pub async fn bulk_delete_read(
        &self,
        selected: &[String],
        by_query: bool,
    ) -> Result<BulkDeleteRead> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let read = self
            .read_current_subtasks(selected, &["summary".to_string()])
            .await
            .context("Failed to look up the issues' sub-tasks")?;
        if !read.missing.is_empty() {
            let one = read.missing.len() == 1;
            let lag = if by_query {
                ". The search a query runs can still list an issue just deleted: try again \
                 shortly"
            } else {
                ""
            };
            bail!(
                "{} {} not exist, or you cannot see {}, so nothing was deleted{lag}",
                describe_keys(&read.missing),
                if one { "does" } else { "do" },
                if one { "it" } else { "them" }
            );
        }
        let mut found = BulkDeleteRead::default();
        for (mut issue, subtasks) in read.issues {
            let summary: Option<String> = field_of(&mut issue, "summary")?;
            found.selected.push(BulkDeleteIssue {
                id: issue.id,
                key: issue.key,
                summary: summary.unwrap_or_default(),
            });
            found
                .subtasks
                .extend(subtasks.into_iter().map(|subtask| BulkDeleteIssue {
                    id: subtask.id,
                    key: subtask.key,
                    summary: subtask.fields.summary.unwrap_or_default(),
                }));
        }
        Ok(found)
    }

    /// Fetches a bulk task's progress, `GET /rest/api/3/bulk/queue/{taskId}`.
    pub async fn bulk_task_progress(&self, task_id: &str) -> Result<BulkTaskProgress> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let url = format!(
            "{}/rest/api/3/bulk/queue/{}",
            self.instance_url(),
            path_segment("task ID", task_id)?
        );
        let response = self.get_json(&url).await?;
        let raw: BulkTaskProgressRaw = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA bulk task response",
        )
        .await?;
        Ok(BulkTaskProgress {
            task_id: raw.task_id.unwrap_or_else(|| task_id.to_string()),
            status: raw.status.unwrap_or_default(),
            progress_percent: raw.progress_percent.unwrap_or_default(),
            total_issue_count: raw.total_issue_count.unwrap_or_default(),
            processed_issue_ids: raw.processed_accessible_issues,
            failed_issues: raw.failed_accessible_issues,
            invalid_or_inaccessible_issue_count: raw
                .invalid_or_inaccessible_issue_count
                .unwrap_or_default(),
            created: task_timestamp(raw.created),
            started: task_timestamp(raw.started),
            updated: task_timestamp(raw.updated),
        })
    }

    /// Lists the transitions `keys` can take in bulk, grouped by workflow,
    /// following the result's cursor.
    pub async fn bulk_transitions(&self, keys: &[String]) -> Result<Vec<BulkTransitionGroup>> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let base = format!(
            "{}{}?issueIdsOrKeys={}",
            self.instance_url(),
            BulkOperation::Transition.path(),
            query_list(keys.iter().map(String::as_str))
        );
        let mut groups = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let url = match &cursor {
                Some(c) => format!("{base}&startingAfter={}", query_value(c)),
                None => base.clone(),
            };
            let response = self.get_json(&url).await?;
            let page: BulkTransitionsRaw = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA bulk transitions response",
            )
            .await?;
            let count = page.available_transitions.len();
            groups.extend(page.available_transitions.into_iter().map(|g| {
                BulkTransitionGroup {
                    issues: g.issues,
                    transitions: g
                        .transitions
                        .into_iter()
                        .map(|t| BulkTransitionOption {
                            id: id_string(&t.transition_id),
                            name: t.transition_name,
                            to_status: t.to.and_then(|to| to.status_name),
                        })
                        .collect(),
                    filtered: g.is_transitions_filtered,
                }
            }));
            match page.starting_after {
                Some(next) if count > 0 && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(groups)
    }

    /// Lists the fields `keys` can be bulk edited in, optionally only those
    /// matching `search`, following the result's cursor.
    pub async fn bulk_editable_fields(
        &self,
        keys: &[String],
        search: Option<&str>,
    ) -> Result<Vec<BulkEditableField>> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let mut base = format!(
            "{}{}?issueIdsOrKeys={}",
            self.instance_url(),
            BulkOperation::Edit.path(),
            query_list(keys.iter().map(String::as_str))
        );
        if let Some(search) = search.filter(|s| !s.is_empty()) {
            base.push_str("&searchText=");
            base.push_str(&query_value(search));
        }
        let mut fields = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let url = match &cursor {
                Some(c) => format!("{base}&startingAfter={}", query_value(c)),
                None => base.clone(),
            };
            let response = self.get_json(&url).await?;
            let page: BulkEditFieldsRaw = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA bulk editable fields response",
            )
            .await?;
            let count = page.fields.len();
            fields.extend(page.fields.into_iter().map(BulkEditableField::from));
            match page.starting_after {
                Some(next) if count > 0 && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(fields)
    }
}

// ── bulk create (sequential) ───────────────────────────────────────────────

/// One issue to create in a bulk create.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BulkIssueSpec {
    /// Optional local alias used to reference this issue from `links` before
    /// its real key exists (e.g. `story-a`). Resolved alias-first, then as a
    /// literal key — so don't reuse a real issue key as an alias.
    #[serde(default)]
    pub alias: Option<String>,
    /// Project key (e.g., `PROJ`).
    pub project: String,
    /// Issue summary / title.
    pub summary: String,
    /// Optional description in JFM markdown — see resource
    /// `jiraiya://specs/jfm` for syntax. JFM is GitHub-style markdown, NOT
    /// JIRA wiki markup (use `##` not `h2.`, triple-backtick fences not
    /// `{code}`, backtick inline code not `{{...}}`).
    #[serde(default)]
    pub description: Option<String>,
    /// Issue type (defaults to `Task`).
    #[serde(default)]
    pub issue_type: Option<String>,
}

/// One dependency link in a bulk create. `inward` and `outward` may each be a
/// local alias minted earlier in the batch or an existing JIRA key.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BulkLinkSpec {
    /// Link type name (e.g., `Blocks`; list options with `jira_link_types`).
    pub link_type: String,
    /// Source (inward) issue — e.g. for `Blocks`, the issue doing the blocking.
    /// May be a batch alias minted earlier in this call or an existing key.
    pub inward: String,
    /// Target (outward) issue — e.g. for `Blocks`, the issue being blocked.
    /// May be a batch alias minted earlier in this call or an existing key.
    pub outward: String,
}

/// The input of `jiraiya jira bulk create`: the same `issues`, `links` and
/// `fail_fast` as the `jira_bulk_create` tool's parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkCreateInput {
    /// Issues to create, in order.
    #[serde(default)]
    pub issues: Vec<BulkIssueSpec>,
    /// Links to create after the issues.
    #[serde(default)]
    pub links: Vec<BulkLinkSpec>,
    /// Stop at the first failure.
    #[serde(default)]
    pub fail_fast: bool,
}

/// Parses a `jiraiya jira bulk create` file (YAML or JSON), rejecting unknown
/// keys in it and in each issue and link, so a misspelt `issue_type` is an
/// error rather than a silently created `Task`.
///
/// # Errors
///
/// When the file does not parse, or names a key the batch does not take.
pub fn parse_bulk_create_input(text: &str) -> Result<BulkCreateInput> {
    const ISSUE_KEYS: &[&str] = &["alias", "project", "summary", "description", "issue_type"];
    const LINK_KEYS: &[&str] = &["link_type", "inward", "outward"];
    let value: serde_json::Value = serde_norway::from_str(text)
        .context("Failed to parse the bulk create file as YAML or JSON")?;
    for (list, allowed) in [("issues", ISSUE_KEYS), ("links", LINK_KEYS)] {
        let entries = value.get(list).and_then(serde_json::Value::as_array);
        for (n, entry) in entries.into_iter().flatten().enumerate() {
            let unknown: Vec<&str> = entry
                .as_object()
                .into_iter()
                .flat_map(serde_json::Map::keys)
                .map(String::as_str)
                .filter(|k| !allowed.contains(k))
                .collect();
            if !unknown.is_empty() {
                bail!(
                    "Entry {} of `{list}` has unknown {} {}; it takes {}",
                    n + 1,
                    if unknown.len() == 1 { "key" } else { "keys" },
                    unknown.join(", "),
                    allowed.join(", ")
                );
            }
        }
    }
    serde_json::from_value(value).context("Failed to read the bulk create file")
}

/// Per-issue outcome in a [`BulkCreateReport`].
#[derive(Debug, Serialize)]
pub struct BulkIssueResult {
    /// The spec's alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Whether the issue was created.
    pub ok: bool,
    /// The new key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The new issue's API URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_url: Option<String>,
    /// Why the create failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether a create reported as failed may nonetheless have happened,
    /// its response being lost or a server or gateway error: `error` says
    /// how to check.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub may_exist: bool,
}

/// Per-link outcome in a [`BulkCreateReport`]. `inward`/`outward` echo the
/// request (alias or key), not the resolved key.
#[derive(Debug, Serialize)]
pub struct BulkLinkResult {
    /// Link type name.
    pub link_type: String,
    /// Inward endpoint as given.
    pub inward: String,
    /// Outward endpoint as given.
    pub outward: String,
    /// Whether the link was created.
    pub ok: bool,
    /// Why it was not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Tallies for a [`BulkCreateReport`].
#[derive(Debug, Serialize)]
pub struct BulkSummary {
    /// Issues created.
    pub issues_created: usize,
    /// Issues that failed.
    pub issues_failed: usize,
    /// Links created.
    pub links_created: usize,
    /// Links that failed or were skipped.
    pub links_failed: usize,
    /// Whether `fail_fast`, or a cancellation, stopped the batch.
    pub stopped_early: bool,
}

/// Structured result of a [`run_bulk_create`] batch.
#[derive(Debug, Serialize)]
pub struct BulkCreateReport {
    /// Per-issue outcomes.
    pub issues: Vec<BulkIssueResult>,
    /// Per-link outcomes.
    pub links: Vec<BulkLinkResult>,
    /// Tallies.
    pub summary: BulkSummary,
}

impl BulkCreateReport {
    /// Whether anything failed.
    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.summary.issues_failed > 0 || self.summary.links_failed > 0
    }

    /// How many of the issues reported as failed may have been created.
    #[must_use]
    pub fn may_exist(&self) -> usize {
        self.issues.iter().filter(|issue| issue.may_exist).count()
    }

    /// What a batch of `issues` issues and `links` links did, and how many of
    /// them it did not send, in one line: the record of a cancelled call.
    #[must_use]
    pub fn progress(&self, issues: usize, links: usize) -> String {
        let created: Vec<String> = self
            .issues
            .iter()
            .filter_map(|issue| {
                let key = issue.key.as_ref()?;
                Some(match &issue.alias {
                    Some(alias) => format!("{alias}={key}"),
                    None => key.clone(),
                })
            })
            .collect();
        let made: Vec<String> = self
            .links
            .iter()
            .filter(|link| link.ok)
            .map(|link| format!("{} {} {}", link.inward, link.link_type, link.outward))
            .collect();
        let failed_issues = self.issues.iter().enumerate().filter_map(|(n, issue)| {
            let error = issue.error.as_ref()?;
            Some(format!("issue {}: {error}", n + 1))
        });
        let failed_links = self.links.iter().filter_map(|link| {
            let error = link.error.as_ref()?;
            Some(format!(
                "link {} {} {}: {error}",
                link.inward, link.link_type, link.outward
            ))
        });
        let failures: Vec<String> = failed_issues.chain(failed_links).collect();
        let mut progress = format!(
            "Issues: {} of {issues} created{}, {} failed, {} not sent. Links: {} of {links} \
             made{}, {} failed or skipped, {} not sent.",
            self.summary.issues_created,
            in_brackets(&created),
            self.summary.issues_failed,
            issues.saturating_sub(self.issues.len()),
            self.summary.links_created,
            in_brackets(&made),
            self.summary.links_failed,
            links.saturating_sub(self.links.len()),
        );
        if !failures.is_empty() {
            progress.push_str(&format!(" Failures: {}", failures.join("; ")));
        }
        progress
    }
}

/// `items` as ` (a, b)`, or nothing when there are none.
fn in_brackets(items: &[String]) -> String {
    if items.is_empty() {
        String::new()
    } else {
        format!(" ({})", items.join(", "))
    }
}

/// Refuses a batch with a description holding a mark Jira refuses, or an
/// `attachment:` image, which no new issue has a file for, naming the issue,
/// so that a dry run says so and a run creates nothing.
pub fn check_bulk_descriptions(issues: &[BulkIssueSpec]) -> Result<()> {
    for (index, spec) in issues.iter().enumerate() {
        let Some(markdown) = spec.description.as_deref() else {
            continue;
        };
        let refused = || {
            format!(
                "Issue {} of the batch ({:?}) cannot be created",
                index + 1,
                spec.summary
            )
        };
        // [`run_bulk_create`] reports what converting a description loses, and
        // why one cannot be converted.
        let adf = match warnings::discard(|| body_to_validated_adf(markdown)) {
            Ok(adf) => adf,
            Err(err) => {
                let unembedded = err
                    .downcast_ref::<AdfValidationError>()
                    .is_some_and(|invalid| invalid.unembedded.is_some());
                if unembedded {
                    return Err(err.context(refused()));
                }
                continue;
            }
        };
        check_marks(&adf).with_context(refused)?;
    }
    Ok(())
}

async fn create_one_issue(
    client: &AtlassianClient,
    spec: &BulkIssueSpec,
) -> Result<JiraCreatedIssue> {
    let issue_type = spec.issue_type.as_deref().unwrap_or("Task");
    let adf = match spec.description.as_deref() {
        Some(md) if !md.is_empty() => Some(body_to_validated_adf(md)?),
        _ => None,
    };
    client
        .create_issue(&spec.project, issue_type, &spec.summary, adf.as_ref(), &[])
        .await
}

/// Creates a batch of JIRA issues and (optionally) dependency links between
/// them, returning a structured report.
///
/// Sequential and continue-on-error by default: each issue then each link is
/// attempted in turn and its outcome recorded. An individual failure never
/// aborts the batch, so already-minted keys are never lost. When `fail_fast`
/// is set, the first failed create or link stops all further calls and the
/// partial report has `stopped_early: true`.
///
/// Link endpoints (`inward`/`outward`) are resolved alias-first, then as a
/// literal key: a string matching an `alias` minted in this batch uses that
/// issue's new key; otherwise it is sent unchanged (an existing key). An
/// endpoint that names an alias whose create failed records the link as a
/// skipped error without an HTTP call.
///
/// A cancelled batch ([`interrupt::requested`]) sends no further request: the
/// report holds what was sent, and has `stopped_early: true` if anything was
/// left.
pub async fn run_bulk_create(
    client: &AtlassianClient,
    issues: &[BulkIssueSpec],
    links: &[BulkLinkSpec],
    fail_fast: bool,
) -> BulkCreateReport {
    let mut issue_results: Vec<BulkIssueResult> = Vec::with_capacity(issues.len());
    let mut link_results: Vec<BulkLinkResult> = Vec::with_capacity(links.len());
    let mut alias_to_key: HashMap<&str, String> = HashMap::new();
    // Each alias whose create failed, and whether it may have happened.
    let mut failed_aliases: HashMap<&str, bool> = HashMap::new();
    let mut summary = BulkSummary {
        issues_created: 0,
        issues_failed: 0,
        links_created: 0,
        links_failed: 0,
        stopped_early: false,
    };

    for spec in issues {
        if interrupt::requested() {
            summary.stopped_early = true;
            break;
        }
        match create_one_issue(client, spec).await {
            Ok(created) => {
                summary.issues_created += 1;
                if let Some(alias) = spec.alias.as_deref() {
                    alias_to_key.insert(alias, created.key.clone());
                }
                issue_results.push(BulkIssueResult {
                    alias: spec.alias.clone(),
                    ok: true,
                    key: Some(created.key),
                    self_url: Some(created.self_url),
                    error: None,
                    may_exist: false,
                });
            }
            Err(e) => {
                summary.issues_failed += 1;
                let may_exist = is_unconfirmed(&e);
                if let Some(alias) = spec.alias.as_deref() {
                    failed_aliases.insert(alias, may_exist);
                }
                issue_results.push(BulkIssueResult {
                    alias: spec.alias.clone(),
                    ok: false,
                    key: None,
                    self_url: None,
                    error: Some(format!("{e:#}")),
                    may_exist,
                });
                if fail_fast {
                    summary.stopped_early = true;
                    break;
                }
            }
        }
    }

    if !summary.stopped_early {
        // Resolve an endpoint alias-first, then as a literal key. `Err` means
        // the endpoint named an alias whose create failed (or never ran).
        let resolve = |endpoint: &str| -> std::result::Result<String, String> {
            if let Some(key) = alias_to_key.get(endpoint) {
                Ok(key.clone())
            } else if let Some(&unconfirmed) = failed_aliases.get(endpoint) {
                let created = if unconfirmed {
                    "may or may not have been created"
                } else {
                    "was not created"
                };
                Err(format!("skipped: alias {endpoint:?} {created}"))
            } else {
                Ok(endpoint.to_string())
            }
        };

        for link in links {
            if interrupt::requested() {
                summary.stopped_early = true;
                break;
            }
            let resolved = resolve(&link.inward)
                .and_then(|inward| resolve(&link.outward).map(|outward| (inward, outward)));
            let outcome = match resolved {
                Ok((inward, outward)) => client
                    .create_issue_link(&link.link_type, &inward, &outward)
                    .await
                    .map_err(|e| format!("{e:#}")),
                Err(reason) => Err(reason),
            };
            let ok = outcome.is_ok();
            if ok {
                summary.links_created += 1;
            } else {
                summary.links_failed += 1;
            }
            link_results.push(BulkLinkResult {
                link_type: link.link_type.clone(),
                inward: link.inward.clone(),
                outward: link.outward.clone(),
                ok,
                error: outcome.err(),
            });
            if !ok && fail_fast {
                summary.stopped_early = true;
                break;
            }
        }
    }

    BulkCreateReport {
        issues: issue_results,
        links: link_results,
        summary,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};
    use crate::test_support::{issue_with_subtasks, mount_delete_read};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_string()).collect()
    }

    fn progress_body(status: &str) -> serde_json::Value {
        serde_json::json!({
            "taskId": "45752",
            "status": status,
            "progressPercent": if status == "COMPLETE" { 100 } else { 40 },
            "totalIssueCount": 2,
            "processedAccessibleIssues": [10047, 10048],
            "invalidOrInaccessibleIssueCount": 0,
            "failedAccessibleIssues": {},
            "created": 1_795_993_223_295_i64,
            "started": 1_795_993_226_906_i64,
            "updated": 1_795_993_227_740_i64,
            "submittedBy": {"accountId": "abc"},
        })
    }

    // ── selection ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn selection_keeps_keys_in_order_without_duplicates_or_blanks() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        let client = mock_client(&server.uri());
        let got =
            resolve_issue_selection(&client, &keys(&["PROJ-2", " PROJ-1 ", "", "PROJ-2"]), None)
                .await
                .unwrap();
        assert_eq!(got, keys(&["PROJ-2", "PROJ-1"]));
    }

    /// Answers one read of `names` for a selection with `issues`, as
    /// `(ID, key)`.
    async fn mount_names(server: &MockServer, names: &[&str], issues: &[(&str, &str)]) {
        let issues: Vec<_> = issues
            .iter()
            .map(|(id, key)| serde_json::json!({"id": id, "key": key, "fields": {}}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": names,
                "fields": ["summary"],
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": issues})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    async fn selected_with_warnings(
        client: &AtlassianClient,
        names: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let names = keys(names);
        let (selected, warnings) =
            warnings::collect(resolve_issue_selection(client, &names, None)).await;
        (selected.unwrap(), warnings)
    }

    /// An issue named by its key and its ID is selected once, by its key, and
    /// one Jira returns nothing for is kept for the operation to refuse
    /// (rust-works/jiraiya#711).
    #[tokio::test]
    async fn selection_takes_an_issue_named_by_key_and_id_once() {
        let server = MockServer::start().await;
        let names = ["10001", "P-1", "P-2", "10002", "P-404"];
        mount_names(&server, &names, &[("10001", "P-1"), ("10002", "P-2")]).await;
        // `P-404` was left out: asked again, alone, and still nothing.
        mount_names(&server, &["P-404"], &[]).await;
        let client = mock_client(&server.uri());
        let (selected, warnings) = selected_with_warnings(&client, &names).await;
        assert_eq!(selected, keys(&["P-1", "P-2", "P-404"]));
        assert_eq!(
            warnings,
            [
                "10001 and P-1 name the same issue, which is taken once",
                "P-2 and 10002 name the same issue, which is taken once",
            ]
        );
    }

    /// An issue named by its ID is named by its key, so that a transition
    /// listing that leaves it out is caught.
    #[tokio::test]
    async fn selection_names_an_issue_given_by_id_by_its_key() {
        let server = MockServer::start().await;
        mount_names(
            &server,
            &["10001", "Q-1"],
            &[("10001", "P-1"), ("2", "Q-1")],
        )
        .await;
        let client = mock_client(&server.uri());
        let (selected, warnings) = selected_with_warnings(&client, &["10001", "Q-1"]).await;
        assert_eq!(selected, keys(&["P-1", "Q-1"]));
        assert!(warnings.is_empty(), "{warnings:?}");
        let err = ensure_every_issue_grouped(&selected, &[group(&["Q-1"], &[("1", "Done")])])
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 issue (P-1)"), "{err}");
    }

    /// A moved issue's old key, and a key in lower case, are replaced by the
    /// current key, which Jira's bulk move insists on
    /// (rust-works/jiraiya#705). Only the old key is worth a warning.
    #[tokio::test]
    async fn selection_sends_each_issue_under_its_current_key() {
        let server = MockServer::start().await;
        mount_names(&server, &["OLD-1", "p-2"], &[("1", "NEW-1"), ("2", "P-2")]).await;
        let client = mock_client(&server.uri());
        let (selected, warnings) = selected_with_warnings(&client, &["OLD-1", "p-2"]).await;
        assert_eq!(selected, keys(&["NEW-1", "P-2"]));
        assert_eq!(
            warnings,
            ["OLD-1 is now NEW-1: the issue has moved, and is taken under its current key"]
        );
    }

    /// A name left unmatched may stand for any issue, so a failed further read
    /// fails the selection.
    #[tokio::test]
    async fn selection_fails_when_a_further_read_fails() {
        let server = MockServer::start().await;
        mount_names(&server, &["OLD-1", "NEW-1"], &[("1", "NEW-1")]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = resolve_issue_selection(&client, &keys(&["OLD-1", "NEW-1"]), None)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.starts_with(
                "Failed to read the issues named: Failed to find which issue each key stands for"
            ),
            "{err}"
        );
        assert!(err.contains("500"), "{err}");
    }

    #[tokio::test]
    async fn selection_fails_when_the_read_fails() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = resolve_issue_selection(&client, &keys(&["P-1"]), None)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.starts_with("Failed to read the issues named"), "{err}");
        assert!(err.contains("403"), "{err}");
    }

    #[tokio::test]
    async fn selection_rejects_both_and_neither() {
        let client = mock_client("http://127.0.0.1:1");
        let both = resolve_issue_selection(&client, &keys(&["PROJ-1"]), Some("project = PROJ"))
            .await
            .unwrap_err();
        assert!(both.to_string().contains("not both"), "{both}");
        let neither = resolve_issue_selection(&client, &[], Some("  "))
            .await
            .unwrap_err();
        assert!(neither.to_string().contains("Name the issues"), "{neither}");
    }

    #[tokio::test]
    async fn selection_rejects_more_than_the_limit() {
        let client = mock_client("http://127.0.0.1:1");
        let many: Vec<String> = (0..=MAX_BULK_ISSUES).map(|n| format!("P-{n}")).collect();
        let err = resolve_issue_selection(&client, &many, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at most 1000"), "{err}");
    }

    #[tokio::test]
    async fn selection_runs_the_jql_query() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"key": "PROJ-1", "fields": {"summary": "a"}},
                    {"key": "PROJ-2", "fields": {"summary": "b"}},
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let got = resolve_issue_selection(&client, &[], Some("project = PROJ"))
            .await
            .unwrap();
        assert_eq!(got, keys(&["PROJ-1", "PROJ-2"]));
    }

    #[tokio::test]
    async fn selection_refuses_a_query_jira_rejects_before_searching() {
        use crate::atlassian::jql_check::test_support::{mount_rejected_jql, refuse};
        // Jira's search returns the whole project for this query, dropping
        // the unknown clause; the parser names it.
        const ERROR: &str =
            "Field 'bogus' does not exist or you do not have permission to view it.";
        let server = MockServer::start().await;
        mount_rejected_jql(&server, ERROR).await;
        refuse(&server, "/rest/api/3/search/jql").await;
        let client = mock_client(&server.uri());
        let err = resolve_issue_selection(&client, &[], Some("project = PROJ OR bogus = 1"))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Jira rejected the JQL query: {ERROR}")
        );
    }

    #[tokio::test]
    async fn selection_rejects_an_empty_jql_result() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": []})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = resolve_issue_selection(&client, &[], Some("project = NONE"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matched no issues"), "{err}");
    }

    #[tokio::test]
    async fn selection_rejects_a_jql_result_over_the_limit() {
        let server = MockServer::start().await;
        let issues: Vec<_> = (0..=MAX_BULK_ISSUES)
            .map(|n| serde_json::json!({"key": format!("P-{n}"), "fields": {"summary": "s"}}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": issues})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = resolve_issue_selection(&client, &[], Some("project = P"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("more than 1000"), "{err}");
    }

    /// Jira's bulk move refuses a parent key in lower case
    /// (rust-works/jiraiya#705).
    #[test]
    fn move_sends_the_parent_in_upper_case() {
        let body = move_request_body(
            &keys(&["P-1"]),
            "DEST",
            "10113",
            Some("dest-7"),
            &MoveMappings::default(),
            true,
        )
        .unwrap();
        assert!(
            body["targetToSourcesMapping"]["DEST,10113,DEST-7"].is_object(),
            "{body}"
        );
    }

    #[test]
    fn a_submit_names_the_issues_its_request_holds() {
        let said = |body: serde_json::Value| {
            let error = unconfirmed_submit(BulkOperation::Delete, &body)
                .response_unread(anyhow::anyhow!("bad body"));
            error.to_string().split(':').next().unwrap().to_string()
        };
        let many: Vec<String> = (1..=12).map(|n| format!("A-{n}")).collect();
        assert_eq!(
            said(delete_request_body(&many, true)),
            "The bulk delete of A-1, A-2, A-3, A-4, A-5, A-6, A-7, A-8, A-9, A-10 and 2 more \
             may have been submitted"
        );
        // Every group of a transition, and every mapping of a move.
        assert_eq!(
            said(serde_json::json!({"bulkTransitionInputs": [
                {"selectedIssueIdsOrKeys": ["A-1"]},
                {"selectedIssueIdsOrKeys": ["B-1"]},
            ]})),
            "The bulk delete of A-1, B-1 may have been submitted"
        );
        assert_eq!(
            said(serde_json::json!({"targetToSourcesMapping": {
                "P,1": {"issueIdsOrKeys": ["A-1"]},
                "P,2": {"issueIdsOrKeys": ["A-2"]},
            }})),
            "The bulk delete of A-1, A-2 may have been submitted"
        );
        assert_eq!(
            said(serde_json::json!({})),
            "The bulk delete may have been submitted"
        );
    }

    #[test]
    fn describe_keys_names_ten_and_counts_the_rest() {
        let few = keys(&["A-1", "A-2"]);
        assert_eq!(describe_keys(&few), "A-1, A-2");
        let many: Vec<String> = (1..=12).map(|n| format!("A-{n}")).collect();
        assert_eq!(
            describe_keys(&many),
            "A-1, A-2, A-3, A-4, A-5, A-6, A-7, A-8, A-9, A-10 and 2 more"
        );
        assert_eq!(issue_count(1), "1 issue");
        assert_eq!(issue_count(3), "3 issues");
    }

    // ── tasks ──────────────────────────────────────────────────────────────

    #[test]
    fn operation_paths_and_nouns() {
        assert_eq!(BulkOperation::Move.path(), "/rest/api/3/bulk/issues/move");
        assert_eq!(
            BulkOperation::Transition.path(),
            "/rest/api/3/bulk/issues/transition"
        );
        assert_eq!(BulkOperation::Edit.path(), "/rest/api/3/bulk/issues/fields");
        assert_eq!(BulkOperation::Move.noun(), "move");
        assert_eq!(BulkOperation::Transition.noun(), "transition");
        assert_eq!(BulkOperation::Edit.noun(), "edit");
        for (op, name) in [
            (BulkOperation::Delete, "delete"),
            (BulkOperation::Watch, "watch"),
            (BulkOperation::Unwatch, "unwatch"),
        ] {
            assert_eq!(op.path(), format!("/rest/api/3/bulk/issues/{name}"));
            assert_eq!(op.noun(), name);
        }
    }

    #[tokio::test]
    async fn submit_posts_the_body_and_returns_the_task() {
        let server = MockServer::start().await;
        let body = serde_json::json!({"sendBulkNotification": false});
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_json(&body))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "45752"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let task = client
            .submit_bulk_operation(BulkOperation::Move, &body)
            .await
            .unwrap();
        assert_eq!(task.task_id, "45752");
    }

    #[tokio::test]
    async fn submit_surfaces_the_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{"message": "Some of the target issuetypes are not valid."}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client
            .submit_bulk_operation(BulkOperation::Move, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("target issuetypes are not valid"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn submit_names_the_operation_when_the_request_cannot_be_sent() {
        let client = mock_client("http://127.0.0.1:1");
        let err = client
            .submit_bulk_operation(BulkOperation::Transition, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to send bulk transition request"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn progress_converts_millisecond_timestamps() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/45752"))
            .respond_with(ResponseTemplate::new(200).set_body_json(progress_body("COMPLETE")))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let p = client.bulk_task_progress("45752").await.unwrap();
        assert_eq!(p.task_id, "45752");
        assert_eq!(p.status, "COMPLETE");
        assert_eq!(p.progress_percent, 100);
        assert_eq!(p.total_issue_count, 2);
        assert_eq!(p.processed_issue_ids, vec![10047, 10048]);
        assert_eq!(p.created.as_deref(), Some("2026-11-29T23:00:23.295Z"));
        assert!(p.is_finished());
        assert_eq!(p.failure(), None);
    }

    #[test]
    fn task_timestamp_keeps_strings_and_drops_other_values() {
        assert_eq!(
            task_timestamp(Some(serde_json::json!("2026-01-01T00:00:00Z"))).as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(task_timestamp(Some(serde_json::json!(true))), None);
        assert_eq!(task_timestamp(None), None);
    }

    #[tokio::test]
    async fn progress_tolerates_a_sparse_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "RUNNING"})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let p = client.bulk_task_progress("7").await.unwrap();
        assert_eq!(p.task_id, "7");
        assert!(!p.is_finished());
        assert_eq!(p.created, None);
    }

    #[tokio::test]
    async fn progress_rejects_an_unsafe_task_id() {
        let client = mock_client("http://127.0.0.1:1");
        let err = client.bulk_task_progress("../x").await.unwrap_err();
        assert!(err.to_string().contains("task ID"), "{err}");
    }

    #[test]
    fn failure_describes_failed_and_invalid_issues() {
        let mut p = BulkTaskProgress {
            task_id: "1".to_string(),
            status: "COMPLETE".to_string(),
            progress_percent: 100,
            total_issue_count: 3,
            processed_issue_ids: vec![1],
            failed_issues: BTreeMap::from([("2".to_string(), vec!["nope".to_string()])]),
            invalid_or_inaccessible_issue_count: 1,
            created: None,
            started: None,
            updated: None,
        };
        let msg = p.failure().unwrap();
        assert!(msg.contains("failed on 1 issue"), "{msg}");
        assert!(msg.contains("skipped 1 issue that was invalid"), "{msg}");
        p.status = "FAILED".to_string();
        assert_eq!(p.failure().unwrap(), "Bulk task 1 ended with status FAILED");
        p.invalid_or_inaccessible_issue_count = 2;
        p.status = "COMPLETE".to_string();
        assert!(p.failure().unwrap().contains("2 issues that were"));
    }

    #[tokio::test]
    async fn wait_polls_until_the_task_finishes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/45752"))
            .respond_with(ResponseTemplate::new(200).set_body_json(progress_body("RUNNING")))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/45752"))
            .respond_with(ResponseTemplate::new(200).set_body_json(progress_body("COMPLETE")))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let p = wait_for_bulk_task(&client, "45752", Duration::from_millis(5), WAIT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(p.status, "COMPLETE");
    }

    #[tokio::test]
    async fn wait_gives_up_after_the_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/45752"))
            .respond_with(ResponseTemplate::new(200).set_body_json(progress_body("RUNNING")))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = wait_for_bulk_task(
            &client,
            "45752",
            Duration::from_millis(5),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("has not finished after 0 s"), "{msg}");
        assert!(
            msg.ends_with(
                "check it later with `jiraiya jira bulk status 45752` (MCP: `jira_bulk_status`)"
            ),
            "{msg}"
        );
    }

    // ── move ───────────────────────────────────────────────────────────────

    fn types() -> Vec<ProjectIssueType> {
        vec![
            ProjectIssueType {
                id: "10114".to_string(),
                name: "Task".to_string(),
                subtask: false,
                hierarchy_level: None,
            },
            ProjectIssueType {
                id: "10115".to_string(),
                name: "Story".to_string(),
                subtask: false,
                hierarchy_level: None,
            },
        ]
    }

    #[test]
    fn issue_type_resolves_by_id_or_name() {
        let t = types();
        assert_eq!(resolve_issue_type("P", "10115", &t).unwrap().name, "Story");
        assert_eq!(resolve_issue_type("P", "story", &t).unwrap().id, "10115");
    }

    #[test]
    fn issue_type_errors_list_the_choices() {
        let t = types();
        let err = resolve_issue_type("P", "Bug", &t).unwrap_err().to_string();
        assert!(err.contains("has no issue type \"Bug\""), "{err}");
        assert!(err.contains("\"Story\" (id: 10115)"), "{err}");
        let none = resolve_issue_type("P", "Bug", &[]).unwrap_err().to_string();
        assert!(none.ends_with("none"), "{none}");
        let mut dup = types();
        dup.push(ProjectIssueType {
            id: "1".to_string(),
            name: "STORY".to_string(),
            subtask: false,
            hierarchy_level: None,
        });
        let err = resolve_issue_type("P", "Story", &dup)
            .unwrap_err()
            .to_string();
        assert!(err.contains("More than one"), "{err}");
    }

    #[tokio::test]
    async fn project_issue_types_reads_the_project() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10002",
                "key": "PROJ",
                "issueTypes": [
                    {"id": "10113", "name": "Subtask", "subtask": true},
                    {"id": "10114", "name": "Task", "subtask": false},
                ],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let got = client.get_project_all_issue_types("PROJ").await.unwrap();
        assert_eq!(got.len(), 2);
        assert!(got[0].subtask);
        assert_eq!(got[1].id, "10114");
    }

    #[test]
    fn move_body_uses_targettosourcesmapping() {
        let body = move_request_body(
            &keys(&["P-1", "P-2"]),
            "DEST",
            "10115",
            None,
            &MoveMappings::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "sendBulkNotification": true,
                "targetToSourcesMapping": {
                    "DEST,10115": {
                        "inferClassificationDefaults": true,
                        "inferFieldDefaults": true,
                        "inferStatusDefaults": true,
                        "inferSubtaskTypeDefault": true,
                        "issueIdsOrKeys": ["P-1", "P-2"],
                    }
                }
            })
        );
    }

    #[test]
    fn move_body_appends_the_parent_and_rejects_commas() {
        let body = move_request_body(
            &keys(&["P-1"]),
            "DEST",
            "10113",
            Some("DEST-9"),
            &MoveMappings::default(),
            false,
        )
        .unwrap();
        assert!(body["targetToSourcesMapping"]["DEST,10113,DEST-9"].is_object());
        assert_eq!(body["sendBulkNotification"], false);
        let err = move_request_body(
            &keys(&["P-1"]),
            "A,B",
            "1",
            None,
            &MoveMappings::default(),
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("comma"), "{err}");
    }

    #[test]
    fn move_body_turns_off_inference_only_for_what_is_mapped() {
        let statuses = MoveMappings {
            statuses: BTreeMap::from([("3".to_string(), vec!["1".to_string(), "2".to_string()])]),
            ..MoveMappings::default()
        };
        let body =
            move_request_body(&keys(&["P-1"]), "DEST", "10115", None, &statuses, true).unwrap();
        assert_eq!(
            body["targetToSourcesMapping"]["DEST,10115"],
            serde_json::json!({
                "inferClassificationDefaults": true,
                "inferFieldDefaults": true,
                "inferStatusDefaults": false,
                "inferSubtaskTypeDefault": true,
                "issueIdsOrKeys": ["P-1"],
                "targetStatus": [{"statuses": {"3": ["1", "2"]}}],
            })
        );

        let fields = MoveMappings {
            fields: BTreeMap::from([(
                "labels".to_string(),
                serde_json::json!({"retain": true, "type": "raw", "value": ["a"]}),
            )]),
            ..MoveMappings::default()
        };
        let body =
            move_request_body(&keys(&["P-1"]), "DEST", "10115", None, &fields, true).unwrap();
        assert_eq!(
            body["targetToSourcesMapping"]["DEST,10115"],
            serde_json::json!({
                "inferClassificationDefaults": true,
                "inferFieldDefaults": false,
                "inferStatusDefaults": true,
                "inferSubtaskTypeDefault": true,
                "issueIdsOrKeys": ["P-1"],
                "targetMandatoryFields": [{"fields": {
                    "labels": {"retain": true, "type": "raw", "value": ["a"]}}}],
            })
        );
    }

    #[test]
    fn move_body_maps_the_subtasks_in_an_entry_of_their_own() {
        // rust-works/jiraiya#658: the shape Jira took live.
        let value = serde_json::json!({"retain": true, "type": "raw", "value": ["a"]});
        let mappings = MoveMappings {
            statuses: BTreeMap::from([("3".to_string(), vec!["1".to_string()])]),
            subtasks: Some(SubtaskMapping {
                issue_type_id: "10113".to_string(),
                keys: keys(&["P-2", "P-3"]),
                statuses: BTreeMap::new(),
                fields: BTreeMap::from([("labels".to_string(), value.clone())]),
            }),
            ..MoveMappings::default()
        };
        let body =
            move_request_body(&keys(&["P-1"]), "DEST", "10115", None, &mappings, true).unwrap();
        assert_eq!(
            body["targetToSourcesMapping"],
            serde_json::json!({
                "DEST,10115": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": false,
                    "inferSubtaskTypeDefault": false,
                    "issueIdsOrKeys": ["P-1"],
                    "targetStatus": [{"statuses": {"3": ["1"]}}],
                },
                "DEST,10113": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": false,
                    "inferStatusDefaults": true,
                    "inferSubtaskTypeDefault": false,
                    "issueIdsOrKeys": ["P-2", "P-3"],
                    "targetMandatoryFields": [{"fields": {"labels": value}}],
                },
            })
        );
    }

    #[test]
    fn move_body_gives_the_subtasks_their_own_status_mappings() {
        // rust-works/jiraiya#742: the shape Jira took live, for a conversion to
        // a subtask type too, where the sub-tasks' entry names no parent.
        let mappings = MoveMappings {
            subtasks: Some(SubtaskMapping {
                issue_type_id: "10113".to_string(),
                keys: keys(&["P-2"]),
                statuses: BTreeMap::from([("4".to_string(), vec!["2".to_string()])]),
                fields: BTreeMap::new(),
            }),
            ..MoveMappings::default()
        };
        let body = move_request_body(
            &keys(&["P-1"]),
            "DEST",
            "10113",
            Some("dest-9"),
            &mappings,
            true,
        )
        .unwrap();
        assert_eq!(
            body["targetToSourcesMapping"],
            serde_json::json!({
                "DEST,10113,DEST-9": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": true,
                    "inferSubtaskTypeDefault": false,
                    "issueIdsOrKeys": ["P-1"],
                },
                "DEST,10113": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": false,
                    "inferSubtaskTypeDefault": false,
                    "issueIdsOrKeys": ["P-2"],
                    "targetStatus": [{"statuses": {"4": ["2"]}}],
                },
            })
        );
    }

    // ── transition ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn bulk_transitions_groups_by_workflow_and_follows_the_cursor() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .and(query_param("issueIdsOrKeys", "P-1,P-2"))
            .and(query_param("startingAfter", "c1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{
                    "issues": ["P-2"],
                    "transitions": [{"transitionId": "5", "transitionName": "Close"}],
                    "isTransitionsFiltered": true,
                }],
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/transition"))
            .and(query_param("issueIdsOrKeys", "P-1,P-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "availableTransitions": [{
                    "issues": ["P-1"],
                    "transitions": [{
                        "transitionId": 21,
                        "transitionName": "In Progress",
                        "to": {"statusId": 10011, "statusName": "In Progress"},
                    }],
                    "isTransitionsFiltered": false,
                }],
                "startingAfter": "c1",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let groups = client
            .bulk_transitions(&keys(&["P-1", "P-2"]))
            .await
            .unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].transitions[0].id, "21");
        assert_eq!(
            groups[0].transitions[0].to_status.as_deref(),
            Some("In Progress")
        );
        assert_eq!(groups[1].issues, keys(&["P-2"]));
        assert!(groups[1].filtered);
        assert_eq!(groups[1].transitions[0].id, "5");
    }

    fn group(issues: &[&str], transitions: &[(&str, &str)]) -> BulkTransitionGroup {
        BulkTransitionGroup {
            issues: keys(issues),
            transitions: transitions
                .iter()
                .map(|(id, name)| BulkTransitionOption {
                    id: (*id).to_string(),
                    name: (*name).to_string(),
                    to_status: None,
                })
                .collect(),
            filtered: false,
        }
    }

    #[test]
    fn every_issue_must_be_grouped() {
        let groups = vec![group(&["P-1"], &[("41", "Done")])];
        ensure_every_issue_grouped(&keys(&["p-1", "10047"]), &groups).unwrap();
        let err = ensure_every_issue_grouped(&keys(&["P-1", "P-3"]), &groups)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Jira offers no bulk transition for 1 issue (P-3)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn selection_drops_keys_that_differ_only_in_case() {
        let server = MockServer::start().await;
        crate::test_support::mount_named_keys(&server).await;
        let client = mock_client(&server.uri());
        let got = resolve_issue_selection(&client, &keys(&["proj-1", "PROJ-1"]), None)
            .await
            .unwrap();
        assert_eq!(got, keys(&["PROJ-1"]));
    }

    #[test]
    fn plan_resolves_the_name_in_each_workflow() {
        let groups = vec![
            group(&["P-1"], &[("21", "In Progress"), ("41", "Done")]),
            group(&["Q-1", "Q-2"], &[("7", "done")]),
            group(&[], &[]),
        ];
        let plan = plan_bulk_transition("Done", &groups).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].transition_id, "41");
        assert_eq!(plan[1].transition_id, "7");
        assert_eq!(plan[1].issues, keys(&["Q-1", "Q-2"]));
        let by_id = plan_bulk_transition("21", &groups[..1]).unwrap();
        assert_eq!(by_id[0].transition_name, "In Progress");
    }

    #[test]
    fn plan_reports_every_workflow_without_a_match() {
        let groups = vec![
            group(&["P-1"], &[("41", "Done")]),
            group(&["Q-1"], &[("7", "Close")]),
            group(&["R-1"], &[]),
        ];
        let err = plan_bulk_transition("Done", &groups)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Q-1: no transition matches"), "{err}");
        assert!(err.contains("\"Close\" (id: 7)"), "{err}");
        assert!(
            err.contains("R-1: no transition matches. Available: none"),
            "{err}"
        );
        assert!(!err.contains("P-1"), "{err}");
    }

    #[test]
    fn plan_rejects_an_ambiguous_name_and_an_empty_result() {
        let groups = vec![group(&["P-1"], &[("1", "Done"), ("2", "DONE")])];
        let err = plan_bulk_transition("done", &groups)
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than one transition"), "{err}");
        let err = plan_bulk_transition("Done", &[]).unwrap_err().to_string();
        assert!(err.contains("No transitions are available"), "{err}");
    }

    #[test]
    fn transition_body_has_one_input_per_workflow() {
        let plan = vec![
            PlannedTransition {
                transition_id: "41".to_string(),
                transition_name: "Done".to_string(),
                issues: keys(&["P-1"]),
            },
            PlannedTransition {
                transition_id: "7".to_string(),
                transition_name: "Done".to_string(),
                issues: keys(&["Q-1"]),
            },
        ];
        assert_eq!(
            transition_request_body(&plan, false),
            serde_json::json!({
                "sendBulkNotification": false,
                "bulkTransitionInputs": [
                    {"selectedIssueIdsOrKeys": ["P-1"], "transitionId": "41"},
                    {"selectedIssueIdsOrKeys": ["Q-1"], "transitionId": "7"},
                ],
            })
        );
    }

    // ── edit ───────────────────────────────────────────────────────────────

    #[test]
    fn actions_come_from_field_ids_and_fixed_entries() {
        let edits = serde_json::json!({
            "labelsFields": [{"fieldId": "labels", "bulkEditMultiSelectFieldOption": "ADD",
                              "labels": [{"name": "x"}]}],
            "multiselectComponents": {"fieldId": "components",
                                      "bulkEditMultiSelectFieldOption": "ADD", "components": []},
            "priority": {"priorityId": "2"},
            "issueType": {"issueTypeId": "1"},
            "status": {"statusId": "3"},
            "originalEstimateField": {"originalEstimateField": "1h"},
            "timeTrackingField": {"timeRemaining": "1h"},
            "singleLineTextFields": [{"fieldId": "customfield_1", "text": "a"},
                                     {"fieldId": "labels", "text": "dup"}],
        });
        let mut sorted = derive_edit_actions(&edits).unwrap();
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                "components",
                "customfield_1",
                "issuetype",
                "labels",
                "priority",
                "status",
                "timeoriginalestimate",
                "timetracking",
            ]
        );
    }

    #[test]
    fn actions_reject_bad_edits() {
        let err = derive_edit_actions(&serde_json::json!([1]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON object"), "{err}");
        let err = derive_edit_actions(&serde_json::json!({}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty"), "{err}");
        let err = derive_edit_actions(&serde_json::json!({"urlFields": [{"url": "x"}]}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`urlFields`"), "{err}");
    }

    #[test]
    fn edit_body_carries_the_edits_actions_and_keys() {
        let edits = serde_json::json!({"priority": {"priorityId": "2"}});
        assert_eq!(
            edit_request_body(&keys(&["P-1"]), &edits, &keys(&["priority"]), true),
            serde_json::json!({
                "editedFieldsInput": {"priority": {"priorityId": "2"}},
                "selectedActions": ["priority"],
                "selectedIssueIdsOrKeys": ["P-1"],
                "sendBulkNotification": true,
            })
        );
    }

    #[test]
    fn delete_and_watch_bodies_name_the_issues() {
        assert_eq!(
            delete_request_body(&keys(&["P-1", "Q-2"]), false),
            serde_json::json!({
                "selectedIssueIdsOrKeys": ["P-1", "Q-2"],
                "sendBulkNotification": false,
            })
        );
        assert_eq!(
            watch_request_body(&keys(&["P-1"])),
            serde_json::json!({"selectedIssueIdsOrKeys": ["P-1"]})
        );
    }

    #[tokio::test]
    async fn editable_fields_pass_the_search_and_clean_the_message() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .and(query_param("issueIdsOrKeys", "P-1"))
            .and(query_param("searchText", "fix ver"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "fixVersions", "name": "Fix versions", "type": "fixVersions",
                     "isRequired": false,
                     "multiSelectFieldOptions": ["ADD", "REMOVE", "REPLACE", "REMOVE_ALL"],
                     "unavailableMessage": "{0}NOTE{1}: The project has no versions."},
                    {"id": "priority", "name": "Priority", "type": "priority",
                     "isRequired": true, "multiSelectFieldOptions": null,
                     "unavailableMessage": null},
                ],
                "startingAfter": null,
                "endingBefore": null,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let fields = client
            .bulk_editable_fields(&keys(&["P-1"]), Some("fix ver"))
            .await
            .unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].multi_select_options.len(), 4);
        assert_eq!(
            fields[0].unavailable.as_deref(),
            Some("NOTE: The project has no versions.")
        );
        assert!(fields[1].required);
        assert_eq!(fields[1].unavailable, None);
    }

    #[tokio::test]
    async fn editable_fields_normalise_their_options() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "priority", "name": "Priority", "type": "priority",
                     "fieldOptions": [
                        {"priority": "High", "id": "2", "description": "x"},
                        {"description": "no id"},
                        {"id": null, "optionId": 5},
                     ]},
                    {"id": "issuetype", "name": "Issue Type", "type": "issuetype",
                     "fieldOptions": [{"id": "10114", "issueType": "Task"}]},
                    {"id": "customfield_1", "name": "Flagged", "type": "x",
                     "fieldOptions": [{"optionId": 10000, "value": "Impediment",
                                       "isDisabled": false}]},
                ],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let fields = client
            .bulk_editable_fields(&keys(&["P-1"]), None)
            .await
            .unwrap();
        let options = |n: usize| {
            fields[n]
                .options
                .iter()
                .map(|o| (o.id.as_str(), o.name.as_str()))
                .collect::<Vec<_>>()
        };
        assert_eq!(options(0), [("2", "High"), ("5", "5")]);
        assert_eq!(options(1), [("10114", "Task")]);
        assert_eq!(options(2), [("10000", "Impediment")]);
        let yaml = serde_norway::to_string(&fields[2]).unwrap();
        assert!(
            yaml.contains("options:\n- id: '10000'\n  name: Impediment"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn editable_fields_follow_the_cursor_and_stop_on_a_repeat() {
        let server = MockServer::start().await;
        // Every page names the same cursor: the loop follows it once, then
        // stops instead of spinning.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [{"id": "labels", "name": "Labels", "type": "labels"}],
                "startingAfter": "same",
            })))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let fields = client
            .bulk_editable_fields(&keys(&["P-1"]), None)
            .await
            .unwrap();
        assert_eq!(fields.len(), 2);
    }

    // ── bulk create input ──────────────────────────────────────────────────

    #[test]
    fn bulk_create_input_rejects_unknown_keys() {
        let ok: BulkCreateInput =
            serde_norway::from_str("issues:\n  - project: P\n    summary: S\n").unwrap();
        assert_eq!(ok.issues.len(), 1);
        assert!(!ok.fail_fast);
        let err = serde_norway::from_str::<BulkCreateInput>("issue: []\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn strict_parse_rejects_unknown_nested_keys() {
        let ok = parse_bulk_create_input(
            "issues:\n  - {project: P, summary: S, issue_type: Bug}\nlinks: []\n",
        )
        .unwrap();
        assert_eq!(ok.issues[0].issue_type.as_deref(), Some("Bug"));
        let err = parse_bulk_create_input("issues:\n  - {project: P, summary: S, type: Bug}\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Entry 1 of `issues` has unknown key type"),
            "{err}"
        );
        let err = parse_bulk_create_input(
            "links:\n  - {link_type: B, inward: a, outward: b, from: x, to: y}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown keys from, to"), "{err}");
        let err = parse_bulk_create_input("issues: 3").unwrap_err();
        assert!(format!("{err:#}").contains("Failed to read"), "{err:#}");
        let err = parse_bulk_create_input("{: x").unwrap_err();
        assert!(err.to_string().contains("Failed to parse"), "{err}");
    }

    #[test]
    fn subtask_moves_need_a_parent() {
        let sub = ProjectIssueType {
            id: "1".to_string(),
            name: "Subtask".to_string(),
            subtask: true,
            hierarchy_level: None,
        };
        let err = check_move_parent(&sub, None).unwrap_err().to_string();
        assert!(err.contains("subtask type"), "{err}");
        check_move_parent(&sub, Some("P-1")).unwrap();
        check_move_parent(&types()[0], None).unwrap();
    }

    #[test]
    fn report_has_failures() {
        let mut report = BulkCreateReport {
            issues: vec![],
            links: vec![],
            summary: BulkSummary {
                issues_created: 1,
                issues_failed: 0,
                links_created: 0,
                links_failed: 0,
                stopped_early: false,
            },
        };
        assert!(!report.has_failures());
        report.summary.links_failed = 1;
        assert!(report.has_failures());
    }

    // ── sub-tasks of a bulk delete ─────────────────────────────────────────

    fn subtask(key: &str) -> String {
        key.to_string()
    }

    #[test]
    fn subtask_count_is_singular_for_one() {
        assert_eq!(subtask_count(0), "0 sub-tasks");
        assert_eq!(subtask_count(1), "1 sub-task");
        assert_eq!(subtask_count(3), "3 sub-tasks");
    }

    #[test]
    fn describe_delete_names_the_issues_and_their_subtasks() {
        let selected = keys(&["P-1", "Q-1"]);
        assert_eq!(
            describe_delete("2 issues", &selected, &[]),
            "2 issues (P-1, Q-1), which have no sub-tasks"
        );
        assert_eq!(
            describe_delete("2 issues", &selected, &[subtask("P-2")]),
            "2 issues (P-1, Q-1) and their 1 sub-task (P-2)"
        );
        let one = keys(&["P-1"]);
        assert_eq!(
            describe_delete("1 issue", &one, &[]),
            "1 issue (P-1), which has no sub-tasks"
        );
        assert_eq!(
            describe_delete("1 issue", &one, &[subtask("P-2"), subtask("P-3")]),
            "1 issue (P-1) and its 2 sub-tasks (P-2, P-3)"
        );
        let many: Vec<String> = (2..14).map(|n| format!("P-{n}")).collect();
        assert_eq!(
            describe_delete("the 2 issues the JQL query matches", &selected, &many),
            "the 2 issues the JQL query matches (P-1, Q-1) and their 12 sub-tasks \
             (P-2, P-3, P-4, P-5, P-6, P-7, P-8, P-9, P-10, P-11 and 2 more)"
        );
    }

    /// Fails the test if any search is sent.
    async fn refuse_searches(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    /// rust-works/jiraiya#692: the sub-tasks are read from the selected issues
    /// themselves, 100 a request, since a search misses one just created.
    #[tokio::test]
    async fn bulk_delete_subtasks_reads_each_chunk_of_selected_issues() {
        let server = MockServer::start().await;
        let selected: Vec<String> = (1..=101).map(|n| format!("P-{n}")).collect();
        let refs: Vec<&str> = selected.iter().map(String::as_str).collect();
        let first: Vec<serde_json::Value> = refs[..100]
            .iter()
            .map(|key| match *key {
                // P-2 is in the selection too, and its sub-tasks field here
                // names it in another case: not counted.
                "P-1" => issue_with_subtasks(key, key, &[("201", "P-200"), ("x", "p-2")]),
                key => issue_with_subtasks(key, key, &[]),
            })
            .collect();
        mount_delete_read(&server, &refs[..100], first).await;
        mount_delete_read(
            &server,
            &refs[100..],
            vec![issue_with_subtasks("101", "P-101", &[("202", "P-201")])],
        )
        .await;
        refuse_searches(&server).await;
        let found = mock_client(&server.uri())
            .bulk_delete_subtasks(&selected, false)
            .await
            .unwrap();
        assert_eq!(found, keys(&["P-200", "P-201"]));
    }

    /// A sub-task that is selected itself is not counted again, whether the
    /// selection names it by ID or by a key it had before it moved. As many
    /// issues came back as were asked for, so no key is read on its own.
    #[tokio::test]
    async fn bulk_delete_subtasks_leaves_out_a_subtask_selected_by_id_or_former_key() {
        let server = MockServer::start().await;
        let selected = ["P-1", "10002", "OLD-3"];
        mount_delete_read(
            &server,
            &selected,
            vec![
                issue_with_subtasks(
                    "10001",
                    "P-1",
                    &[("10002", "P-2"), ("10003", "NEW-3"), ("10004", "P-4")],
                ),
                issue_with_subtasks("10002", "P-2", &[]),
                issue_with_subtasks("10003", "NEW-3", &[]),
            ],
        )
        .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let found = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&selected), false)
            .await
            .unwrap();
        assert_eq!(found, keys(&["P-4"]));
    }

    /// An issue that moved is not called missing alongside one that is: with
    /// fewer issues back than keys, each unmatched key is read on its own.
    #[tokio::test]
    async fn bulk_delete_subtasks_reads_each_unmatched_key_of_a_short_answer() {
        let server = MockServer::start().await;
        let selected = ["OLD-1", "P-404"];
        let moved = issue_with_subtasks("10001", "NEW-1", &[("10002", "NEW-2")]);
        mount_delete_read(&server, &selected, vec![moved.clone()]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/OLD-1"))
            .and(query_param("fields", "summary,subtasks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(moved))
            .expect(1)
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&selected), false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "P-404 does not exist, or you cannot see it, so nothing was deleted"
        );
    }

    /// rust-works/jiraiya#490: every selected key that names no issue is
    /// refused, named.
    #[tokio::test]
    async fn bulk_delete_subtasks_refuses_every_issue_it_cannot_read() {
        let server = MockServer::start().await;
        let selected = ["P-1", "P-404", "Q-404"];
        mount_delete_read(
            &server,
            &selected,
            vec![issue_with_subtasks("10001", "P-1", &[("10002", "P-2")])],
        )
        .await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&selected), false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "P-404, Q-404 do not exist, or you cannot see them, so nothing was deleted"
        );
    }

    /// A key a query selected may be one the search index still lists.
    #[tokio::test]
    async fn bulk_delete_subtasks_says_a_query_may_list_a_deleted_issue() {
        let server = MockServer::start().await;
        mount_delete_read(&server, &["P-404"], vec![]).await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&["P-404"]), true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "P-404 does not exist, or you cannot see it, so nothing was deleted. The search a \
             query runs can still list an issue just deleted: try again shortly"
        );
    }

    #[tokio::test]
    async fn bulk_delete_subtasks_propagates_a_failed_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&["P-1"]), false)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("Failed to look up the issues' sub-tasks"),
            "{err}"
        );
        assert!(err.contains("400"), "{err}");

        // So is a failed read of a key asked for on its own: only a 404
        // says the issue is not there.
        let server = MockServer::start().await;
        mount_delete_read(&server, &["P-1"], vec![]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&["P-1"]), false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read issue P-1"),
            "{err:#}"
        );
    }

    /// A `subtasks` field that cannot be read is an error, not a count of none.
    #[tokio::test]
    async fn bulk_delete_subtasks_refuses_a_subtasks_field_it_cannot_parse() {
        let server = MockServer::start().await;
        mount_delete_read(
            &server,
            &["P-1"],
            vec![serde_json::json!({"id": "1", "key": "P-1", "fields": {"subtasks": "many"}})],
        )
        .await;
        let err = mock_client(&server.uri())
            .bulk_delete_subtasks(&keys(&["P-1"]), false)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to parse the subtasks of issue P-1"),
            "{err:#}"
        );
    }

    /// rust-works/jiraiya#727: issues are matched by ID, or by key where Jira
    /// gave none, and one that was not asked about is a difference.
    #[test]
    fn a_bulk_delete_holds_to_the_issues_it_asked_about() {
        let issue = |id: &str, key: &str| BulkDeleteIssue {
            id: id.to_string(),
            key: key.to_string(),
            summary: "S".to_string(),
        };
        let read = |selected: Vec<BulkDeleteIssue>, subtasks: Vec<BulkDeleteIssue>| {
            BulkDeleteRead { selected, subtasks }
        };
        let asked = read(vec![issue("1", "P-1")], vec![issue("", "P-2")]);
        asked.ensure_unchanged(&asked.clone()).unwrap();
        // A sub-task that was selected is still the same issue.
        asked
            .ensure_unchanged(&read(vec![issue("1", "P-1"), issue("", "P-2")], vec![]))
            .unwrap();
        let err = asked
            .ensure_unchanged(&read(vec![issue("9", "P-1")], vec![issue("", "P-3")]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a sub-task was added: P-3 (S); P-1 (S) was not among the issues."),
            "{err}"
        );
    }

    // ── cancelled bulk create (rust-works/jiraiya#582) ─────────────────────

    fn issue_specs(aliases: &[&str]) -> Vec<BulkIssueSpec> {
        aliases
            .iter()
            .map(|alias| {
                serde_json::from_value(serde_json::json!({
                    "alias": alias, "project": "PROJ", "summary": alias
                }))
                .unwrap()
            })
            .collect()
    }

    fn blocks(inward: &str, outward: &str) -> BulkLinkSpec {
        BulkLinkSpec {
            link_type: "Blocks".to_string(),
            inward: inward.to_string(),
            outward: outward.to_string(),
        }
    }

    fn created(key: &str) -> ResponseTemplate {
        ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "100", "key": key, "self": format!("https://example.atlassian.net/{key}")
        }))
    }

    /// Mocks the create of the issue summarised `summary`.
    fn create_of(summary: &str) -> wiremock::MockBuilder {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"fields": {"summary": summary}}),
            ))
    }

    #[tokio::test]
    async fn a_cancelled_batch_waits_for_the_create_in_flight_and_sends_no_more() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        create_of("a")
            .respond_with(created("PROJ-1"))
            .expect(1)
            .mount(&server)
            .await;
        create_of("b")
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: created("PROJ-2"),
            })
            .expect(1)
            .mount(&server)
            .await;
        create_of("c")
            .respond_with(created("PROJ-3"))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let issues = issue_specs(&["a", "b", "c"]);
        let links = [blocks("a", "b")];
        let report =
            interrupt::scope(token, run_bulk_create(&client, &issues, &links, false)).await;

        assert!(report.summary.stopped_early);
        assert!(!report.has_failures());
        assert_eq!(
            report.progress(3, 1),
            "Issues: 2 of 3 created (a=PROJ-1, b=PROJ-2), 0 failed, 1 not sent. \
             Links: 0 of 1 made, 0 failed or skipped, 1 not sent."
        );
    }

    #[tokio::test]
    async fn a_batch_cancelled_among_its_links_makes_no_more() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(201),
            })
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let links = [blocks("PROJ-1", "PROJ-2"), blocks("PROJ-3", "PROJ-4")];
        let report = interrupt::scope(token, run_bulk_create(&client, &[], &links, false)).await;

        assert!(report.summary.stopped_early);
        assert_eq!(
            report.progress(0, 2),
            "Issues: 0 of 0 created, 0 failed, 0 not sent. Links: 1 of 2 made \
             (PROJ-1 Blocks PROJ-2), 0 failed or skipped, 1 not sent."
        );
    }

    #[tokio::test]
    async fn a_batch_cancelled_during_its_last_request_has_left_nothing_out() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        create_of("a")
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: created("PROJ-1"),
            })
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let issues = issue_specs(&["a"]);
        let report = interrupt::scope(token, run_bulk_create(&client, &issues, &[], false)).await;

        assert!(!report.summary.stopped_early);
        assert_eq!(report.summary.issues_created, 1);
    }

    #[tokio::test]
    async fn a_batch_already_cancelled_sends_nothing() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());

        let issues = issue_specs(&["a"]);
        let links = [blocks("PROJ-1", "PROJ-2")];
        let report = interrupt::scope(
            cancelled(),
            run_bulk_create(&client, &issues, &links, false),
        )
        .await;

        assert!(report.summary.stopped_early);
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(
            report.progress(1, 1),
            "Issues: 0 of 1 created, 0 failed, 1 not sent. Links: 0 of 1 made, \
             0 failed or skipped, 1 not sent."
        );
    }

    #[tokio::test]
    async fn the_progress_of_a_batch_names_what_failed() {
        let server = MockServer::start().await;
        create_of("a")
            .respond_with(ResponseTemplate::new(400).set_body_string("no such project"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let issues = issue_specs(&["a"]);
        let links = [blocks("a", "PROJ-2")];
        let progress = run_bulk_create(&client, &issues, &links, false)
            .await
            .progress(1, 1);

        assert!(
            progress.starts_with(
                "Issues: 0 of 1 created, 1 failed, 0 not sent. Links: 0 of 1 made, \
                 1 failed or skipped, 0 not sent. Failures: issue 1: "
            ),
            "{progress}"
        );
        assert!(progress.contains("no such project"), "{progress}");
        assert!(
            progress.ends_with("; link a Blocks PROJ-2: skipped: alias \"a\" was not created"),
            "{progress}"
        );
    }

    #[test]
    fn a_description_that_cannot_be_converted_is_left_to_the_run() {
        // The run reports why for that issue, and the check goes on to the next.
        let mut issues = issue_specs(&["a", "b"]);
        issues[0].description = Some("[`code`]{underline}".to_string());
        check_bulk_descriptions(&issues).unwrap();

        issues[1].description = Some("***\n{breakout=wide}\n".to_string());
        let err = format!("{:#}", check_bulk_descriptions(&issues).unwrap_err());
        assert!(err.contains("Issue 2 of the batch"), "{err}");
    }

    #[test]
    fn a_batch_with_an_attachment_image_is_refused() {
        // Issue rust-works/jiraiya#915.
        let issues: Vec<BulkIssueSpec> = serde_json::from_value(serde_json::json!([
            {"project": "P", "summary": "A", "description": "Text"},
            {"project": "P", "summary": "B", "description": "![a](attachment:a.png)"}
        ]))
        .unwrap();
        let err = format!("{:#}", check_bulk_descriptions(&issues).unwrap_err());
        assert!(err.contains("Issue 2 of the batch (\"B\")"), "{err}");
        assert!(err.contains("`attachment:a.png`"), "{err}");
    }
}
