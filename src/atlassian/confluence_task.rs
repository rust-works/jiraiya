//! Confluence tasks (action items): wire and output types, the filter a
//! listing takes, and the helpers that turn user input into it.
//!
//! The requests themselves are made by
//! [`ConfluenceApi`](crate::atlassian::confluence_api::ConfluenceApi)
//! (`list_tasks`, `get_task`, `set_task_status`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use tracing::debug;

use crate::atlassian::adf::AdfNode;
use crate::atlassian::confluence_types::{parse_version_date, ConfluenceBody};

/// Whether a task is done, as the tasks API names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TaskStatus {
    /// Not done yet.
    Incomplete,
    /// Done.
    Complete,
}

impl TaskStatus {
    /// Parses `incomplete` or `complete`, ignoring case and surrounding space.
    pub fn parse(raw: &str) -> Result<Self> {
        [Self::Incomplete, Self::Complete]
            .into_iter()
            .find(|s| s.as_str().eq_ignore_ascii_case(raw.trim()))
            .with_context(|| {
                format!("Invalid task status \"{raw}\"; expected \"incomplete\" or \"complete\"")
            })
    }

    /// The value the API uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete",
            Self::Complete => "complete",
        }
    }
}

/// A task as `GET /wiki/api/v2/tasks` returns it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfluenceTaskEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) local_id: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) space_id: Option<String>,
    #[serde(default)]
    pub(crate) page_id: Option<String>,
    #[serde(default)]
    pub(crate) blog_post_id: Option<String>,
    #[serde(default)]
    pub(crate) created_by: Option<String>,
    #[serde(default)]
    pub(crate) assigned_to: Option<String>,
    #[serde(default)]
    pub(crate) completed_by: Option<String>,
    #[serde(default)]
    pub(crate) created_at: Option<String>,
    #[serde(default)]
    pub(crate) updated_at: Option<String>,
    #[serde(default)]
    pub(crate) due_at: Option<String>,
    #[serde(default)]
    pub(crate) completed_at: Option<String>,
    #[serde(default)]
    pub(crate) body: Option<ConfluenceBody>,
}

/// A Confluence task (action item).
///
/// Field names follow the tasks API. `text` is the task's content flattened
/// to one line for display (see [`task_text`]); the page's JFM, from
/// `confluence read`, remains the editable form.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfluenceTask {
    /// Task ID, the one `get`, `complete` and `reopen` take.
    pub id: String,
    /// The `localId` of the `taskItem` in the containing page's ADF.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_id: Option<String>,
    /// `incomplete` or `complete`.
    pub status: String,
    /// The task's content as one line of text.
    pub text: String,
    /// ID of the space holding the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// ID of the page holding the task, when it is on a page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    /// ID of the blog post holding the task, when it is on one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blog_post_id: Option<String>,
    /// Account ID of the assignee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_to: Option<String>,
    /// When the task is due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    /// Account ID of the task's creator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// When the task was created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Account ID of whoever completed the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<String>,
    /// When the task was completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// When the task was last updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl ConfluenceTask {
    /// Where the task lives: `page <id>`, `blogpost <id>`, or `-` when the
    /// API names neither.
    pub fn container(&self) -> String {
        match (&self.page_id, &self.blog_post_id) {
            (Some(page), _) => format!("page {page}"),
            (None, Some(post)) => format!("blogpost {post}"),
            (None, None) => "-".to_string(),
        }
    }
}

impl From<ConfluenceTaskEntry> for ConfluenceTask {
    fn from(e: ConfluenceTaskEntry) -> Self {
        // The API sends a whole `doc`; any node is accepted, so a body without
        // a `version` still has text. One that is not ADF leaves the text empty
        // rather than failing the whole listing.
        let text = e
            .body
            .and_then(|body| body.atlas_doc_format)
            .and_then(|adf| match serde_json::from_str::<AdfNode>(&adf.value) {
                Ok(root) => Some(task_text(&root)),
                Err(err) => {
                    debug!(task_id = %e.id, %err, "Confluence task body is not ADF");
                    None
                }
            })
            .unwrap_or_default();
        Self {
            id: e.id,
            local_id: e.local_id,
            status: e.status.unwrap_or_default(),
            text,
            space_id: e.space_id,
            page_id: e.page_id,
            blog_post_id: e.blog_post_id,
            assigned_to: e.assigned_to,
            due_at: e.due_at,
            created_by: e.created_by,
            created_at: e.created_at,
            completed_by: e.completed_by,
            completed_at: e.completed_at,
            updated_at: e.updated_at,
        }
    }
}

/// One response of a task listing.
///
/// Pass `next_cursor` back as the cursor to fetch the next one.
#[derive(Debug, Clone, Serialize)]
pub struct TaskPage {
    /// Tasks in this response.
    pub results: Vec<ConfluenceTask>,
    /// Opaque cursor for the next response, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// The outcome of completing or reopening a task.
#[derive(Debug, Clone, Serialize)]
pub struct TaskStatusChange {
    /// The task after the change.
    pub task: ConfluenceTask,
    /// False when the task already had the requested status, so nothing was
    /// sent (every status update adds a version to the containing page).
    pub changed: bool,
}

/// A task listing's filters as a user gives them: a space key, `me` or an
/// account ID for people, and ISO 8601 dates.
///
/// [`ConfluenceApi::resolve_task_query`](crate::atlassian::confluence_api::ConfluenceApi::resolve_task_query)
/// turns it into a [`TaskFilter`].
#[derive(Debug, Clone, Default)]
pub struct TaskQuery {
    /// Only tasks with this status.
    pub status: Option<TaskStatus>,
    /// Only tasks assigned to this account ID, or to the caller for `me`.
    pub assignee: Option<String>,
    /// Only tasks created by this account ID (or `me`).
    pub created_by: Option<String>,
    /// Only tasks completed by this account ID (or `me`).
    pub completed_by: Option<String>,
    /// Only tasks in the space with this key.
    pub space: Option<String>,
    /// Only tasks on this page.
    pub page_id: Option<String>,
    /// Only tasks on this blog post.
    pub blog_post_id: Option<String>,
    /// Only tasks due at or after this date or timestamp.
    pub due_from: Option<String>,
    /// Only tasks due at or before this date (the whole UTC day) or timestamp.
    pub due_to: Option<String>,
    /// Only tasks created at or after this date or timestamp.
    pub created_from: Option<String>,
    /// Only tasks created at or before this date (the whole UTC day) or timestamp.
    pub created_to: Option<String>,
    /// Only tasks completed at or after this date or timestamp.
    pub completed_from: Option<String>,
    /// Only tasks completed at or before this date (the whole UTC day) or timestamp.
    pub completed_to: Option<String>,
}

/// A task listing's filters in the form the API takes: account and space IDs,
/// and inclusive bounds in epoch milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskFilter {
    /// `status`.
    pub status: Option<TaskStatus>,
    /// `assigned-to`.
    pub assigned_to: Option<String>,
    /// `created-by`.
    pub created_by: Option<String>,
    /// `completed-by`.
    pub completed_by: Option<String>,
    /// `space-id`.
    pub space_id: Option<String>,
    /// `page-id`.
    pub page_id: Option<String>,
    /// `blogpost-id`.
    pub blog_post_id: Option<String>,
    /// `due-at-from`.
    pub due_from: Option<i64>,
    /// `due-at-to`.
    pub due_to: Option<i64>,
    /// `created-at-from`.
    pub created_from: Option<i64>,
    /// `created-at-to`.
    pub created_to: Option<i64>,
    /// `completed-at-from`.
    pub completed_from: Option<i64>,
    /// `completed-at-to`.
    pub completed_to: Option<i64>,
}

impl TaskFilter {
    /// The query parameters this filter sends, in a fixed order.
    pub(crate) fn query_pairs(&self) -> Vec<(&'static str, String)> {
        let text = [
            ("status", self.status.map(|s| s.as_str().to_string())),
            ("assigned-to", self.assigned_to.clone()),
            ("created-by", self.created_by.clone()),
            ("completed-by", self.completed_by.clone()),
            ("space-id", self.space_id.clone()),
            ("page-id", self.page_id.clone()),
            ("blogpost-id", self.blog_post_id.clone()),
        ];
        let millis = [
            ("due-at-from", self.due_from),
            ("due-at-to", self.due_to),
            ("created-at-from", self.created_from),
            ("created-at-to", self.created_to),
            ("completed-at-from", self.completed_from),
            ("completed-at-to", self.completed_to),
        ];
        text.into_iter()
            .filter_map(|(name, value)| value.map(|v| (name, v)))
            .chain(
                millis
                    .into_iter()
                    .filter_map(|(name, value)| value.map(|v| (name, v.to_string()))),
            )
            .collect()
    }
}

/// Which end of a date range a bound is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundEnd {
    /// The earliest instant included.
    From,
    /// The latest instant included.
    To,
}

/// Converts an ISO 8601 date or timestamp to the epoch milliseconds the tasks
/// API takes for one end of an inclusive range.
///
/// A timestamp without an offset is in UTC. A date alone is a whole UTC day:
/// its first millisecond as a lower bound and its last as an upper one, so
/// `--due-to 2026-12-31` includes tasks due during that day.
pub(crate) fn date_bound_millis(raw: &str, end: BoundEnd) -> Result<i64> {
    let trimmed = raw.trim();
    let start = parse_version_date(trimmed)?;
    let date_only =
        trimmed.parse::<jiff::civil::Date>().is_ok() && !trimmed.contains(['T', 't', ' ']);
    let instant = if date_only && end == BoundEnd::To {
        start
            .checked_add(jiff::SignedDuration::from_hours(24))
            .and_then(|next| next.checked_sub(jiff::SignedDuration::from_millis(1)))
            .with_context(|| format!("Date \"{trimmed}\" is out of range"))?
    } else {
        start
    };
    Ok(instant.as_millisecond())
}

/// Flattens a task's ADF content (usually a `doc`) to one line of text.
///
/// Text is kept; a mention becomes its display text (`@Name`), a date its
/// `YYYY-MM-DD`, an emoji its text, and a status lozenge or card its text or
/// URL set off by spaces. Runs of whitespace collapse to one space and
/// control characters are dropped, so the result is safe to print in a table.
pub fn task_text(root: &AdfNode) -> String {
    let mut raw = String::new();
    push_task_text(root, &mut raw);
    raw.split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The string attribute `name` of `node`, if it has one.
fn attr<'a>(node: &'a AdfNode, name: &str) -> Option<&'a str> {
    node.attrs.as_ref()?.get(name)?.as_str()
}

fn push_task_text(node: &AdfNode, out: &mut String) {
    let inline = match node.node_type.as_str() {
        "text" => node.text.clone(),
        "mention" => attr(node, "text")
            .map(str::to_string)
            .or_else(|| attr(node, "id").map(|id| format!("@{id}"))),
        "date" => attr(node, "timestamp")
            .and_then(|ms| ms.parse::<i64>().ok())
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map(|ts| jiff::tz::Offset::UTC.to_datetime(ts).date().to_string()),
        "emoji" => attr(node, "text")
            .or_else(|| attr(node, "shortName"))
            .map(str::to_string),
        "status" => attr(node, "text").map(|text| format!(" {text} ")),
        "inlineCard" => attr(node, "url").map(|url| format!(" {url} ")),
        "hardBreak" => Some(" ".to_string()),
        _ => None,
    };
    if let Some(text) = inline {
        out.push_str(&text);
        return;
    }
    for child in node.content.iter().flatten() {
        push_task_text(child, out);
        if is_block(child) {
            out.push(' ');
        }
    }
}

/// Whether `node` is a block that should be separated from what follows.
fn is_block(node: &AdfNode) -> bool {
    matches!(
        node.node_type.as_str(),
        "paragraph"
            | "heading"
            | "bulletList"
            | "orderedList"
            | "listItem"
            | "codeBlock"
            | "taskItem"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn doc(content: serde_json::Value) -> AdfNode {
        serde_json::from_value(serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": content,
        }))
        .unwrap()
    }

    #[test]
    fn task_status_parses_and_names_api_values() {
        assert_eq!(TaskStatus::parse("complete").unwrap(), TaskStatus::Complete);
        assert_eq!(
            TaskStatus::parse(" INCOMPLETE ").unwrap(),
            TaskStatus::Incomplete
        );
        assert_eq!(TaskStatus::Complete.as_str(), "complete");
        assert_eq!(TaskStatus::Incomplete.as_str(), "incomplete");
        let err = TaskStatus::parse("done").unwrap_err().to_string();
        assert!(err.contains("\"done\""), "{err}");
    }

    #[test]
    fn task_text_keeps_mentions_dates_emoji_and_cards() {
        let adf = doc(serde_json::json!([{
            "type": "paragraph",
            "content": [
                {"type": "text", "text": "Ship it "},
                {"type": "text", "text": "now", "marks": [{"type": "strong"}]},
                {"type": "text", "text": " with "},
                {"type": "mention", "attrs": {"id": "acc-1", "text": "@Alice"}},
                {"type": "text", "text": " by "},
                {"type": "date", "attrs": {"timestamp": "1798675200000"}},
                {"type": "hardBreak"},
                {"type": "emoji", "attrs": {"shortName": ":tada:", "text": "🎉"}},
                {"type": "status", "attrs": {"text": "BLOCKED"}},
                {"type": "inlineCard", "attrs": {"url": "https://example.com/x"}},
            ]
        }]));
        assert_eq!(
            task_text(&adf),
            "Ship it now with @Alice by 2026-12-31 🎉 BLOCKED https://example.com/x"
        );
    }

    #[test]
    fn task_text_falls_back_for_bare_mentions_and_emoji() {
        let adf = doc(serde_json::json!([{
            "type": "paragraph",
            "content": [
                {"type": "mention", "attrs": {"id": "acc-1"}},
                {"type": "text", "text": " "},
                {"type": "emoji", "attrs": {"shortName": ":tada:"}},
                {"type": "date", "attrs": {"timestamp": "not a number"}},
            ]
        }]));
        assert_eq!(task_text(&adf), "@acc-1 :tada:");
    }

    #[test]
    fn task_text_separates_blocks_and_drops_control_characters() {
        let adf = doc(serde_json::json!([
            {"type": "paragraph", "content": [{"type": "text", "text": "one\u{1b}[31m  two\n"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "three"}]},
            {"type": "bulletList", "content": [
                {"type": "listItem", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "four"}]}
                ]},
                {"type": "listItem", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "five"}]}
                ]}
            ]},
        ]));
        assert_eq!(task_text(&adf), "one[31m two three four five");
    }

    #[test]
    fn task_text_accepts_a_body_that_is_not_a_versioned_doc() {
        for body in [
            serde_json::json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "no version"}]}
            ]}),
            serde_json::json!({"type": "taskItem", "content": [{"type": "text", "text": "bare item"}]}),
        ] {
            let task: ConfluenceTask = entry(serde_json::json!({
                "id": "1",
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            }))
            .into();
            assert!(!task.text.is_empty(), "{body}");
            assert!(task.text.contains(' '), "{}", task.text);
        }
    }

    fn entry(json: serde_json::Value) -> ConfluenceTaskEntry {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn task_from_entry_flattens_body_and_keeps_fields() {
        let body = serde_json::json!({
            "type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Do it"}]}]
        })
        .to_string();
        let task: ConfluenceTask = entry(serde_json::json!({
            "id": "301",
            "localId": "t1",
            "status": "incomplete",
            "spaceId": "100",
            "pageId": "200",
            "blogPostId": null,
            "assignedTo": "acc-1",
            "dueAt": "2026-12-30T13:00:00.000Z",
            "createdBy": "acc-2",
            "createdAt": "2026-11-29T23:26:16.082Z",
            "completedBy": null,
            "completedAt": null,
            "updatedAt": null,
            "body": {"atlas_doc_format": {"representation": "atlas_doc_format", "value": body}}
        }))
        .into();
        assert_eq!(task.text, "Do it");
        assert_eq!(task.container(), "page 200");
        let json = serde_json::to_value(&task).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "301",
                "localId": "t1",
                "status": "incomplete",
                "text": "Do it",
                "spaceId": "100",
                "pageId": "200",
                "assignedTo": "acc-1",
                "dueAt": "2026-12-30T13:00:00.000Z",
                "createdBy": "acc-2",
                "createdAt": "2026-11-29T23:26:16.082Z",
            })
        );
    }

    #[test]
    fn task_from_entry_without_a_usable_body_has_no_text() {
        for body in [
            serde_json::Value::Null,
            serde_json::json!({"atlas_doc_format": {"value": "not json"}}),
        ] {
            let task: ConfluenceTask =
                entry(serde_json::json!({"id": "1", "blogPostId": "9", "body": body})).into();
            assert_eq!(task.text, "");
            assert_eq!(task.status, "");
            assert_eq!(task.container(), "blogpost 9");
        }
        let task: ConfluenceTask = entry(serde_json::json!({"id": "1"})).into();
        assert_eq!(task.container(), "-");
    }

    #[test]
    fn filter_query_pairs_names_every_parameter() {
        let filter = TaskFilter {
            status: Some(TaskStatus::Complete),
            assigned_to: Some("a".into()),
            created_by: Some("b".into()),
            completed_by: Some("c".into()),
            space_id: Some("1".into()),
            page_id: Some("2".into()),
            blog_post_id: Some("3".into()),
            due_from: Some(10),
            due_to: Some(11),
            created_from: Some(12),
            created_to: Some(13),
            completed_from: Some(14),
            completed_to: Some(15),
        };
        let pairs = filter.query_pairs();
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("status", "complete"),
                ("assigned-to", "a"),
                ("created-by", "b"),
                ("completed-by", "c"),
                ("space-id", "1"),
                ("page-id", "2"),
                ("blogpost-id", "3"),
                ("due-at-from", "10"),
                ("due-at-to", "11"),
                ("created-at-from", "12"),
                ("created-at-to", "13"),
                ("completed-at-from", "14"),
                ("completed-at-to", "15"),
            ]
        );
        assert!(TaskFilter::default().query_pairs().is_empty());
    }

    #[test]
    fn date_bounds_cover_whole_utc_days() {
        // 2026-12-31T00:00:00Z
        let midnight = 1_798_675_200_000;
        assert_eq!(
            date_bound_millis("2026-12-31", BoundEnd::From).unwrap(),
            midnight
        );
        assert_eq!(
            date_bound_millis(" 2026-12-31 ", BoundEnd::To).unwrap(),
            midnight + 86_400_000 - 1
        );
    }

    #[test]
    fn date_bounds_keep_timestamps_exact() {
        let midnight = 1_798_675_200_000;
        for end in [BoundEnd::From, BoundEnd::To] {
            assert_eq!(
                date_bound_millis("2026-12-31T00:00:00Z", end).unwrap(),
                midnight
            );
            assert_eq!(
                date_bound_millis("2026-12-31T00:00:00", end).unwrap(),
                midnight
            );
            assert_eq!(
                date_bound_millis("2026-12-31T11:00:00+11:00", end).unwrap(),
                midnight
            );
        }
    }

    #[test]
    fn date_bounds_reject_what_is_not_a_date() {
        let err = date_bound_millis("next week", BoundEnd::From)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Invalid ISO 8601 date"), "{err}");
    }
}
