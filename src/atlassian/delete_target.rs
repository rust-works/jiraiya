//! Reads the target of a Jira delete before its dry run or its confirmation
//! prompt (rust-works/jiraiya#490).
//!
//! A dry run that only echoed the ID said "Would delete version 99999." for a
//! version that did not exist, so it could not confirm the right thing was
//! about to go. Each method here reads one kind of target and returns a short
//! description that names it (`version 10001 (1.0)`), for the prompt and the
//! dry run to show. A target Jira does not return fails with an error that
//! says so, before anything is deleted.
//!
//! A question can wait for its answer, and these deletes cannot be undone, so
//! after a `y` the target is read again and the delete refused when it is no
//! longer what was asked about: [`DeleteTarget::recheck`] for most of them
//! (rust-works/jiraiya#728), [`AtlassianClient::recheck_issue_delete`] for an
//! issue and its sub-tasks (rust-works/jiraiya#727). Jira offers no
//! conditional delete, so a change made between that read and the request is
//! still not seen.

use std::fmt;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::atlassian::adf_compare::same_document;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_types::{
    AgileSprint, JiraIssueSubtasks, WorklogEstimate, WorklogWriteOptions,
};
use crate::atlassian::request_url::path_segment;
use crate::utils::terminal;

/// Explains a failed read of a delete's target. A 404 means the target does
/// not exist, or the caller may not see it: Jira and Confluence answer both
/// the same way. Other errors are returned unchanged.
pub fn missing_target(err: anyhow::Error, target: &str) -> anyhow::Error {
    missing_target_of(err, target, "deleted")
}

/// [`missing_target`] for a removal that is not a delete: the message says
/// nothing was `done` (`removed`, `revoked`).
pub fn missing_target_of(err: anyhow::Error, target: &str, done: &str) -> anyhow::Error {
    let missing = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 404, .. })
    );
    if missing {
        err.context(format!(
            "{} does not exist, or you cannot see it, so nothing was {done}",
            capitalised(target)
        ))
    } else {
        err
    }
}

/// `target` with its first character upper-cased, to start a sentence with
/// a description from this module.
pub fn capitalised(target: &str) -> String {
    let mut chars = target.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// How many changes a refusal names, and how many added sub-tasks, before it
/// counts the rest.
const NAMED_CHANGES: usize = 10;

/// What a failure of the read made after an answer is given to say.
pub(crate) const UNREAD_AFTER_ANSWER: &str =
    "Nothing was deleted: the read made again after your answer failed";

/// A target of a delete as read: what names it, and what must still be as it
/// was when a question about it is answered.
#[derive(Debug, Clone)]
pub struct DeleteTarget {
    /// `version 10001 (1.0)`.
    pub name: String,
    /// `version 10001`.
    subject: String,
    /// `version`.
    noun: &'static str,
    /// What is compared, each under the words a refusal names it by: what a
    /// person writes into the item, the state it is in, and what `name` shows.
    /// What Jira computes about it is left out.
    compared: Vec<(&'static str, Value)>,
}

impl fmt::Display for DeleteTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl DeleteTarget {
    /// The `noun` that `subject` names, read with `details` to show and
    /// `compared` to hold it to.
    fn new(
        subject: String,
        noun: &'static str,
        details: &[String],
        compared: Vec<(&'static str, Value)>,
    ) -> Self {
        Self {
            name: named(&subject, details),
            subject,
            noun,
            compared,
        }
    }

    /// Checks this target, which a question about deleting it was asked
    /// about, against `now`, the same read made again after the answer.
    ///
    /// # Errors
    ///
    /// When the second read failed, as it does for a target deleted meanwhile,
    /// or something compared differs: bodies as [`same_document`] compares
    /// them.
    pub fn recheck(&self, now: Result<Self>) -> Result<()> {
        self.recheck_action(now, "deleted", "a delete")
    }

    /// [`Self::recheck`] for a version merge, whose prompt asked about merging
    /// (and deleting) a version.
    pub fn recheck_merge(&self, now: Result<Self>) -> Result<()> {
        self.recheck_action(now, "merged", "a merge")
    }

    fn recheck_action(&self, now: Result<Self>, done: &str, action: &str) -> Result<()> {
        let now = now.with_context(|| {
            if done == "deleted" {
                UNREAD_AFTER_ANSWER.to_string()
            } else {
                format!("Nothing was {done}: the read made again after your answer failed")
            }
        })?;
        let mut changed: Vec<&str> = self
            .compared
            .iter()
            .zip(&now.compared)
            .filter(|((_, asked), (_, found))| !same_document(Some(asked), Some(found)))
            .map(|((label, _), _)| *label)
            .collect();
        changed.dedup();
        let Some((last, rest)) = changed.split_last() else {
            return Ok(());
        };
        let changed = if rest.is_empty() {
            (*last).to_string()
        } else {
            format!("{} and {last}", rest.join(", "))
        };
        let renamed = if now.name == self.name {
            String::new()
        } else {
            format!(". It is now {}", now.name)
        };
        anyhow::bail!(
            "{} was not {done}: {changed} changed while you were asked, and {action} cannot be \
             undone{renamed}. Nothing was {done}: look at the {}, then run the command again",
            capitalised(&self.subject),
            self.noun
        )
    }
}

/// The values at the pointers of `fields` in `value`, each under its words, for
/// [`DeleteTarget::recheck`]. One that is not there is `null`.
fn compared(value: &Value, fields: &[(&'static str, &str)]) -> Vec<(&'static str, Value)> {
    fields
        .iter()
        .map(|(label, pointer)| {
            let found = value.pointer(pointer).cloned().unwrap_or(Value::Null);
            (*label, found)
        })
        .collect()
}

/// How many of a board's open sprints a delete names before it counts the
/// rest.
const NAMED_SPRINTS: usize = 10;

/// What deleting board `board_id` takes and keeps, given the `sprints`
/// created on it. Jira Cloud was seen to keep them as they were, naming the
/// deleted board as their origin.
fn board_delete_consequences(board_id: u64, sprints: &[AgileSprint]) -> String {
    let mut text = "Its columns, quick filters and other settings go with it. Its filter and \
                    issues are kept."
        .to_string();
    if sprints.is_empty() {
        return text;
    }
    let (closed, open): (Vec<_>, Vec<_>) = sprints.iter().partition(|s| s.state == "closed");
    let mut named: Vec<String> = open
        .iter()
        .take(NAMED_SPRINTS)
        .map(|s| {
            let name = terminal::line(&s.name);
            format!("sprint {} ({name}, {})", s.id, s.state)
        })
        .collect();
    if open.len() > NAMED_SPRINTS {
        named.push(format!("{} more", open.len() - NAMED_SPRINTS));
    }
    if !closed.is_empty() {
        let s = if closed.len() == 1 { "" } else { "s" };
        named.push(format!("{} closed sprint{s}", closed.len()));
    }
    text.push_str(&format!(
        " So are the sprints created on it: {}. They keep their issues and still name board \
         {board_id} as their origin, and one with no issue on another board can then be reached \
         only by its ID.",
        named.join(", ")
    ));
    text.push_str(
        " To have one not outlive the board, delete it first (`jira sprint delete`, MCP \
         `jira_sprint_delete`); closing a sprint keeps it.",
    );
    text
}

/// An issue as read before its delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueDeleteTarget {
    /// `PROJ-1 (Fix the bug)`.
    pub name: String,
    /// Its sub-tasks, which are deleted with it, when it has any.
    pub subtasks: Option<DeletedSubtasks>,
    /// What was read, to compare after an answer.
    read: JiraIssueSubtasks,
}

impl IssueDeleteTarget {
    /// The issue asked for as `key`, as `read`.
    fn new(key: &str, read: JiraIssueSubtasks) -> Self {
        let name = format!("{key} ({})", terminal::line(&read.summary));
        let subtasks = (!read.subtasks.is_empty()).then(|| DeletedSubtasks {
            count: read.subtask_count(),
            list: terminal::line(&read.subtask_list()),
        });
        Self {
            name,
            subtasks,
            read,
        }
    }
}

/// How the issue read as `now` differs from the one `asked` about in what its
/// delete would remove. A sub-task that is gone is no difference: less is
/// deleted.
fn issue_changes(asked: &JiraIssueSubtasks, now: &JiraIssueSubtasks) -> Vec<String> {
    // Its sub-tasks move with it, under new keys of their own.
    if now.key != asked.key {
        return vec![format!("it moved, and is now {}", terminal::line(&now.key))];
    }
    let mut changes = Vec::new();
    if now.summary != asked.summary {
        changes.push(format!("its summary changed (now {:?})", now.summary));
    }
    let before = |key: &str| asked.subtasks.iter().find(|s| s.key == key);
    let added: Vec<String> = now
        .subtasks
        .iter()
        .filter(|s| before(&s.key).is_none())
        .map(|s| terminal::line(&format!("{} ({})", s.key, s.summary)))
        .collect();
    changes.extend(added_subtasks(&added));
    changes.extend(now.subtasks.iter().filter_map(|s| {
        before(&s.key)
            .filter(|was| was.summary != s.summary)
            .map(|_| {
                format!(
                    "the summary of sub-task {} changed (now {:?})",
                    terminal::line(&s.key),
                    s.summary
                )
            })
    }));
    changes
}

/// `a sub-task was added: PROJ-9 (Late)`, naming up to [`NAMED_CHANGES`] of
/// `added`, or `None` when there are none.
pub(crate) fn added_subtasks(added: &[String]) -> Option<String> {
    let count = added.len();
    let lead = match count {
        0 => return None,
        1 => "a sub-task was added".to_string(),
        n => format!("{n} sub-tasks were added"),
    };
    let mut named = added[..count.min(NAMED_CHANGES)].join(", ");
    if count > NAMED_CHANGES {
        named.push_str(&format!(" and {} more", count - NAMED_CHANGES));
    }
    Some(format!("{lead}: {named}"))
}

/// `changes`, up to [`NAMED_CHANGES`] of them, as one clause.
pub(crate) fn listed_changes(changes: &[String]) -> String {
    let count = changes.len();
    let mut listed = changes[..count.min(NAMED_CHANGES)].join("; ");
    if count > NAMED_CHANGES {
        listed.push_str(&format!("; and {} more changes", count - NAMED_CHANGES));
    }
    listed
}

/// The sub-tasks of an issue about to be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedSubtasks {
    /// `2 sub-tasks`.
    pub count: String,
    /// `PROJ-2 (First), PROJ-3 (Second)`.
    pub list: String,
}

/// `target`, naming a worklog, followed by what deleting it with `options`
/// does beyond removing it.
///
/// A `target` that already ends in parentheses takes the effects inside them:
/// `worklog 100 on PROJ-1 (2h, by A User; watchers not emailed)`.
pub fn with_worklog_effects(target: &str, options: &WorklogWriteOptions) -> String {
    with_effects(target, &delete_effects(options))
}

/// `target` followed by `effects` (` (…)` or empty), joining the two pairs of
/// parentheses.
fn with_effects(target: &str, effects: &str) -> String {
    match (target.strip_suffix(')'), effects.strip_prefix(" (")) {
        (Some(open), Some(more)) => format!("{open}; {more}"),
        _ => format!("{target}{effects}"),
    }
}

/// What a worklog delete's options do beyond removing the worklog: ` (…)`, or
/// empty when every option is Jira's default.
fn delete_effects(options: &WorklogWriteOptions) -> String {
    let mut effects = Vec::new();
    match &options.estimate {
        None => {}
        Some(WorklogEstimate::Auto) => {
            effects.push("remaining estimate increased by the time removed".to_string());
        }
        Some(WorklogEstimate::Leave) => {
            effects.push("remaining estimate left unchanged".to_string());
        }
        Some(WorklogEstimate::New(estimate)) => {
            effects.push(format!("remaining estimate set to {estimate}"));
        }
        Some(WorklogEstimate::Manual(amount)) => {
            effects.push(format!("remaining estimate increased by {amount}"));
        }
    }
    if !options.notify_users {
        effects.push("watchers not emailed".to_string());
    }
    if effects.is_empty() {
        String::new()
    } else {
        format!(" ({})", effects.join("; "))
    }
}

/// A string field of `value`, when it is present and not blank.
fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The date part of a Jira timestamp (`2026-11-01T10:00:00.000+0000`).
fn date(timestamp: &str) -> &str {
    timestamp.get(..10).unwrap_or(timestamp)
}

/// `target (details)`, leaving out blank details, or `target` alone when
/// there are none. The details come from the site and the result is shown in a
/// prompt, so each is put on one line ([`terminal::line()`]).
fn named(target: &str, details: &[String]) -> String {
    let details: Vec<String> = details
        .iter()
        .map(|d| terminal::line(d).trim().to_string())
        .filter(|d| !d.is_empty())
        .collect();
    if details.is_empty() {
        target.to_string()
    } else {
        format!("{target} ({})", details.join(", "))
    }
}

/// `version {id} ({name})`, or `version {id}` when `name` is blank, kept to
/// one terminal line.
pub(crate) fn named_version(id: &str, name: &str) -> String {
    let details: Vec<String> = std::iter::once(name.trim())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    named(&format!("version {id}"), &details)
}

/// `by NAME` and the date of `timestamp_field`, for a comment or worklog.
fn authored(value: &Value, timestamp_field: &str, prefix: &str) -> Vec<String> {
    let mut details = Vec::new();
    if let Some(author) = text(value, "/author/displayName") {
        details.push(format!("by {author}"));
    }
    if let Some(when) = text(value, timestamp_field) {
        details.push(format!("{prefix}{}", date(when)));
    }
    details
}

impl AtlassianClient {
    /// Reads `url` as JSON, explaining a 404 as a missing `target`.
    async fn read_delete_target(&self, url: &str, target: &str) -> Result<Value> {
        self.read_target(url, target, "deleted").await
    }

    /// [`Self::read_delete_target`] for a removal that says nothing was
    /// `done`.
    async fn read_target(&self, url: &str, target: &str, done: &str) -> Result<Value> {
        let response = self.get_json(url).await?;
        let response = Self::ensure_success(response)
            .await
            .map_err(|err| missing_target_of(err, target, done))?;
        Self::parse_json(response, "Failed to parse the item to delete").await
    }

    /// Names project version `version_id`: `version 10001 (1.0)`.
    ///
    /// `GET /rest/api/3/version/{id}`.
    pub async fn version_delete_target(&self, version_id: &str) -> Result<DeleteTarget> {
        self.version_target(version_id, "deleted").await
    }

    /// [`Self::version_delete_target`] for a version merge, explaining a 404 as
    /// `nothing was merged`.
    pub async fn version_merge_target(&self, version_id: &str) -> Result<DeleteTarget> {
        self.version_target(version_id, "merged").await
    }

    async fn version_target(&self, version_id: &str, done: &str) -> Result<DeleteTarget> {
        let target = format!("version {version_id}");
        let url = self.jira_api_url(&format!(
            "version/{}",
            path_segment("version ID", version_id)?
        ));
        let version = self.read_target(&url, &target, done).await?;
        let details: Vec<String> = text(&version, "/name")
            .map(str::to_string)
            .into_iter()
            .collect();
        let held = compared(
            &version,
            &[
                ("its name", "/name"),
                ("its description", "/description"),
                ("its start date", "/startDate"),
                ("its release date", "/releaseDate"),
                ("whether it is released", "/released"),
                ("whether it is archived", "/archived"),
            ],
        );
        Ok(DeleteTarget::new(target, "version", &details, held))
    }

    /// Names component `component_id`: `component 10001 (Backend in PROJ)`.
    ///
    /// `GET /rest/api/3/component/{id}`.
    pub async fn component_delete_target(&self, component_id: &str) -> Result<DeleteTarget> {
        let target = format!("component {component_id}");
        let url = self.jira_api_url(&format!(
            "component/{}",
            path_segment("component ID", component_id)?
        ));
        let component = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = match (text(&component, "/name"), text(&component, "/project")) {
            (Some(name), Some(project)) => vec![format!("{name} in {project}")],
            (Some(name), None) => vec![name.to_string()],
            _ => Vec::new(),
        };
        let held = compared(
            &component,
            &[
                ("its name", "/name"),
                ("its description", "/description"),
                ("its lead", "/lead/accountId"),
                ("its default assignee", "/assigneeType"),
            ],
        );
        Ok(DeleteTarget::new(target, "component", &details, held))
    }

    /// Names comment `comment_id` on issue `key`:
    /// `comment 10001 on PROJ-1 (by A User, 2026-11-01)`.
    ///
    /// `GET /rest/api/3/issue/{key}/comment/{id}`.
    pub async fn comment_delete_target(&self, key: &str, comment_id: &str) -> Result<DeleteTarget> {
        let target = format!("comment {comment_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/comment/{}",
            path_segment("issue key", key)?,
            path_segment("comment ID", comment_id)?
        ));
        let comment = self.read_delete_target(&url, &target).await?;
        let details = authored(&comment, "/created", "");
        let held = compared(&comment, &[("its body", "/body")]);
        Ok(DeleteTarget::new(target, "comment", &details, held))
    }

    /// Names worklog `worklog_id` on issue `key`:
    /// `worklog 100 on PROJ-1 (2h, by A User, started 2026-11-01)`.
    ///
    /// `GET /rest/api/3/issue/{key}/worklog/{id}`.
    pub async fn worklog_delete_target(&self, key: &str, worklog_id: &str) -> Result<DeleteTarget> {
        let target = format!("worklog {worklog_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/worklog/{}",
            path_segment("issue key", key)?,
            path_segment("worklog ID", worklog_id)?
        ));
        let worklog = self.read_delete_target(&url, &target).await?;
        let mut details: Vec<String> = text(&worklog, "/timeSpent")
            .map(str::to_string)
            .into_iter()
            .collect();
        details.extend(authored(&worklog, "/started", "started "));
        let held = compared(
            &worklog,
            &[
                ("its time spent", "/timeSpent"),
                ("its time spent", "/timeSpentSeconds"),
                ("its start time", "/started"),
                ("its comment", "/comment"),
            ],
        );
        Ok(DeleteTarget::new(target, "worklog", &details, held))
    }

    /// Names attachment `attachment_id`: `attachment 10001 (report.pdf)`.
    ///
    /// `GET /rest/api/3/attachment/{id}`.
    pub async fn attachment_delete_target(&self, attachment_id: &str) -> Result<String> {
        let target = format!("attachment {attachment_id}");
        let url = self.jira_api_url(&format!(
            "attachment/{}",
            path_segment("attachment ID", attachment_id)?
        ));
        let attachment = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = text(&attachment, "/filename")
            .map(str::to_string)
            .into_iter()
            .collect();
        Ok(named(&target, &details))
    }

    /// Names remote link `link_id` on issue `key`:
    /// `remote link 10010 on PROJ-1 (Design doc)`.
    ///
    /// `GET /rest/api/3/issue/{key}/remotelink/{id}`.
    pub async fn remote_link_delete_target(
        &self,
        key: &str,
        link_id: &str,
    ) -> Result<DeleteTarget> {
        let target = format!("remote link {link_id} on {key}");
        let url = self.jira_api_url(&format!(
            "issue/{}/remotelink/{}",
            path_segment("issue key", key)?,
            path_segment("remote link ID", link_id)?
        ));
        let link = self.read_delete_target(&url, &target).await?;
        let details: Vec<String> = text(&link, "/object/title")
            .or_else(|| text(&link, "/object/url"))
            .map(str::to_string)
            .into_iter()
            .collect();
        // Its icon and status are an integration's to keep up to date.
        let held = compared(
            &link,
            &[
                ("its title", "/object/title"),
                ("its URL", "/object/url"),
                ("its summary", "/object/summary"),
                ("its relationship", "/relationship"),
            ],
        );
        Ok(DeleteTarget::new(target, "remote link", &details, held))
    }

    /// Names issue link `link_id`: `link 10001 (PROJ-1 blocks PROJ-2)`.
    ///
    /// `GET /rest/api/3/issueLink/{id}`. The inward issue is the one the link
    /// type's outward phrase describes, as `jira link create` takes them.
    pub async fn issue_link_delete_target(&self, link_id: &str) -> Result<String> {
        let target = format!("link {link_id}");
        let url = self.jira_api_url(&format!("issueLink/{}", path_segment("link ID", link_id)?));
        // A link is removed, not deleted, in the commands' own words.
        let link = self.read_target(&url, &target, "removed").await?;
        let inward = text(&link, "/inwardIssue/key");
        let outward = text(&link, "/outwardIssue/key");
        let phrase = text(&link, "/type/outward").or_else(|| text(&link, "/type/name"));
        let details = match (inward, phrase, outward) {
            (Some(inward), Some(phrase), Some(outward)) => {
                vec![format!("{inward} {phrase} {outward}")]
            }
            _ => Vec::new(),
        };
        Ok(named(&target, &details))
    }

    /// Reads issue `key` to name it and the sub-tasks that would go with it.
    /// An issue with sub-tasks is refused without `delete_subtasks`, as Jira
    /// refuses the delete; `allow` says how to set it (`--delete-subtasks`).
    ///
    /// `GET /rest/api/3/issue/{key}?fields=summary,subtasks`.
    pub async fn issue_delete_target(
        &self,
        key: &str,
        delete_subtasks: bool,
        allow: &str,
    ) -> Result<IssueDeleteTarget> {
        let target = IssueDeleteTarget::new(key, self.get_issue_subtasks(key).await?);
        if let Some(subtasks) = target.subtasks.as_ref().filter(|_| !delete_subtasks) {
            anyhow::bail!(
                "Not deleting {}: it has {}: {}. Jira refuses to delete an issue with \
                 sub-tasks unless they are deleted with it; pass {allow} to do that",
                target.name,
                subtasks.count,
                subtasks.list
            );
        }
        Ok(target)
    }

    /// Reads issue `key` again after a question about deleting it, read as
    /// `asked`, was answered, and returns it as it is now.
    ///
    /// # Errors
    ///
    /// When the read fails, or the issue has moved, its summary or that of a
    /// sub-task has changed, or it has a sub-task that was not there: a
    /// deleted issue cannot be restored (rust-works/jiraiya#727).
    ///
    /// `GET /rest/api/3/issue/{key}?fields=summary,subtasks`.
    pub async fn recheck_issue_delete(
        &self,
        key: &str,
        asked: &IssueDeleteTarget,
    ) -> Result<IssueDeleteTarget> {
        let now = self
            .get_issue_subtasks(key)
            .await
            .map_err(|err| missing_target(err, &format!("issue {key}")))
            .context(UNREAD_AFTER_ANSWER)?;
        let changes = issue_changes(&asked.read, &now);
        if !changes.is_empty() {
            anyhow::bail!(
                "{key} was not deleted: while you were asked, {}. A deleted issue cannot be \
                 restored, so nothing was deleted: look at the issue, then run the command again",
                listed_changes(&changes)
            );
        }
        Ok(IssueDeleteTarget::new(key, now))
    }

    /// Names saved filter `filter_id`: `filter 10000 (My bugs)`.
    pub async fn filter_delete_target(&self, filter_id: &str) -> Result<DeleteTarget> {
        let target = format!("filter {filter_id}");
        let filter = self
            .get_filter(filter_id)
            .await
            .map_err(|err| missing_target(err, &target))?;
        let held = vec![
            ("its name", json!(filter.name)),
            ("its description", json!(filter.description)),
            ("its JQL", json!(filter.jql)),
        ];
        Ok(DeleteTarget::new(target, "filter", &[filter.name], held))
    }

    /// Names sprint `sprint_id`: `sprint 5 (Sprint 5, closed)`.
    pub async fn sprint_delete_target(&self, sprint_id: u64) -> Result<DeleteTarget> {
        let target = format!("sprint {sprint_id}");
        let sprint = self
            .get_sprint(sprint_id)
            .await
            .map_err(|err| missing_target(err, &target))?;
        let held = vec![
            ("its name", json!(sprint.name)),
            ("its state", json!(sprint.state)),
            ("its goal", json!(sprint.goal)),
            ("its start date", json!(sprint.start_date)),
            ("its end date", json!(sprint.end_date)),
        ];
        let details = [sprint.name, sprint.state];
        Ok(DeleteTarget::new(target, "sprint", &details, held))
    }

    /// Names board `board_id` (`board 7 (Team, scrum)`), and says what a
    /// delete of it keeps: among them the sprints created on it, which Jira
    /// does not delete with it.
    ///
    /// A team-managed project's board, which Jira does not delete, fails.
    ///
    /// `GET /rest/agile/1.0/board/{boardId}`, and for a scrum board its
    /// sprints.
    pub async fn board_delete_target(&self, board_id: u64) -> Result<(DeleteTarget, String)> {
        let target = format!("board {board_id}");
        let board = self
            .get_board(board_id)
            .await
            .map_err(|err| missing_target(err, &target))?;
        if board.id != board_id {
            anyhow::bail!(
                "Jira answered a lookup of board {board_id} with board {}, so nothing was deleted",
                board.id
            );
        }
        if board.board_type == "simple" {
            anyhow::bail!(
                "Board {board_id} is the board of a team-managed project, which Jira cannot \
                 delete, so nothing was deleted"
            );
        }
        // Only a scrum board has sprints: Jira refuses to list another's.
        let sprints: Vec<AgileSprint> = if board.board_type == "scrum" {
            self.get_sprints(board_id, None, 0)
                .await
                .with_context(|| {
                    format!(
                        "Could not read the sprints of board {board_id}, so nothing was deleted"
                    )
                })?
                .sprints
                .into_iter()
                // A board also lists other boards' sprints that hold its issues.
                .filter(|sprint| sprint.origin_board_id == Some(board_id))
                .collect()
        } else {
            Vec::new()
        };
        let consequences = board_delete_consequences(board_id, &sprints);
        let held = vec![
            ("its name", json!(board.name)),
            ("its type", json!(board.board_type)),
            (
                "the sprints created on it",
                json!(sprints
                    .iter()
                    .map(|s| (s.id, &s.name, &s.state))
                    .collect::<Vec<_>>()),
            ),
        ];
        let details = [board.name, board.board_type];
        let target = DeleteTarget::new(target, "board", &details, held);
        Ok((target, consequences))
    }

    /// Reads the watchers of issue `key` to name the watcher `user` that a
    /// removal would take off it: `watcher abc123 (A User)`.
    ///
    /// `None` means `user` is not watching the issue, so there is nothing to
    /// remove. When Jira lists only some of the watchers (the caller may not
    /// see them all) it cannot say, and the watcher is named by `user` alone:
    /// the removal itself finds out. A missing issue fails, and so does a
    /// `user` Jira does not know, as the removal does.
    ///
    /// `GET /rest/api/3/issue/{key}/watchers`.
    pub async fn watcher_removal_target(&self, key: &str, user: &str) -> Result<Option<String>> {
        self.require_account_id("The watcher", user)?;
        let list = self
            .get_watchers(key)
            .await
            .map_err(|err| missing_target_of(err, &format!("issue {key}"), "removed"))?;
        let target = format!("watcher {user}");
        match self.watching_in(&list, key, user).await? {
            Some(false) => Ok(None),
            Some(true) => {
                let kind = self.jira_user_id();
                let name = list
                    .watchers
                    .iter()
                    .find(|w| kind.matches(w.id(), user))
                    .map(|w| w.display_name.clone())
                    .filter(|name| name != user);
                Ok(Some(named(&target, &name.into_iter().collect::<Vec<_>>())))
            }
            None => Ok(Some(target)),
        }
    }

    /// Reads the votes on issue `key` and says whether the current user has
    /// voted, so a withdrawal has a vote to take. A missing issue fails, as
    /// does one whose votes cannot be read.
    ///
    /// `GET /rest/api/3/issue/{key}/votes`.
    pub async fn vote_removal_target(&self, key: &str) -> Result<bool> {
        Ok(self.get_votes(key).await?.has_voted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    /// Answers `GET route` with `body`.
    async fn serve(server: &MockServer, route: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    /// The whole error chain, one message per line.
    fn chain(err: &anyhow::Error) -> String {
        format!("{err:#}")
    }

    #[test]
    fn delete_effects_name_every_non_default_option() {
        let with = |estimate, notify_users| WorklogWriteOptions {
            estimate,
            notify_users,
            visibility: None,
        };
        assert_eq!(delete_effects(&with(None, true)), "");
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Auto), true)),
            " (remaining estimate increased by the time removed)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Leave), false)),
            " (remaining estimate left unchanged; watchers not emailed)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::New("0m".to_string())), true)),
            " (remaining estimate set to 0m)"
        );
        assert_eq!(
            delete_effects(&with(Some(WorklogEstimate::Manual("1h".to_string())), true)),
            " (remaining estimate increased by 1h)"
        );
        assert_eq!(
            delete_effects(&with(None, false)),
            " (watchers not emailed)"
        );
    }

    #[test]
    fn with_effects_shares_the_targets_parentheses() {
        assert_eq!(
            with_effects("worklog 1 on P-1 (2h)", " (watchers not emailed)"),
            "worklog 1 on P-1 (2h; watchers not emailed)"
        );
        assert_eq!(
            with_effects("worklog 1 on P-1", " (watchers not emailed)"),
            "worklog 1 on P-1 (watchers not emailed)"
        );
        assert_eq!(
            with_effects("worklog 1 on P-1 (2h)", ""),
            "worklog 1 on P-1 (2h)"
        );
    }

    #[tokio::test]
    async fn each_target_is_named_from_what_jira_returns() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/api/3/version/10001",
            serde_json::json!({"id": "10001", "name": "1.0"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/component/10002",
            serde_json::json!({"id": "10002", "name": "Backend", "project": "PROJ"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/comment/10003",
            serde_json::json!({
                "id": "10003",
                "author": {"displayName": "A User"},
                "created": "2026-11-01T10:00:00.000+0000"
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/worklog/100",
            serde_json::json!({
                "id": "100",
                "timeSpent": "2h",
                "author": {"displayName": "A User"},
                "started": "2026-11-02T09:00:00.000+0000"
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/attachment/10004",
            serde_json::json!({"id": "10004", "filename": "report.pdf"}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/10010",
            serde_json::json!({"id": 10010, "object": {"url": "https://example.com", "title": "Design doc"}}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/issueLink/10005",
            serde_json::json!({
                "id": "10005",
                "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"}
            }),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/filter/10000",
            serde_json::json!({"id": "10000", "name": "My bugs", "jql": "assignee = currentUser()"}),
        )
        .await;
        serve(
            &server,
            "/rest/agile/1.0/sprint/5",
            serde_json::json!({"id": 5, "name": "Sprint 5", "state": "closed"}),
        )
        .await;
        let client = mock_client(&server.uri());

        assert_eq!(
            client.version_delete_target("10001").await.unwrap().name,
            "version 10001 (1.0)"
        );
        assert_eq!(
            client.component_delete_target("10002").await.unwrap().name,
            "component 10002 (Backend in PROJ)"
        );
        assert_eq!(
            client
                .comment_delete_target("PROJ-1", "10003")
                .await
                .unwrap()
                .name,
            "comment 10003 on PROJ-1 (by A User, 2026-11-01)"
        );
        assert_eq!(
            client
                .worklog_delete_target("PROJ-1", "100")
                .await
                .unwrap()
                .name,
            "worklog 100 on PROJ-1 (2h, by A User, started 2026-11-02)"
        );
        assert_eq!(
            client.attachment_delete_target("10004").await.unwrap(),
            "attachment 10004 (report.pdf)"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "10010")
                .await
                .unwrap()
                .name,
            "remote link 10010 on PROJ-1 (Design doc)"
        );
        assert_eq!(
            client.issue_link_delete_target("10005").await.unwrap(),
            "link 10005 (PROJ-1 blocks PROJ-2)"
        );
        assert_eq!(
            client.filter_delete_target("10000").await.unwrap().name,
            "filter 10000 (My bugs)"
        );
        assert_eq!(
            client.sprint_delete_target(5).await.unwrap().name,
            "sprint 5 (Sprint 5, closed)"
        );
    }

    /// What Jira leaves out is left out of the name, rather than failing.
    #[tokio::test]
    async fn a_target_without_details_is_named_by_its_id() {
        let server = MockServer::start().await;
        let bare = serde_json::json!({"id": "1"});
        for route in [
            "/rest/api/3/version/1",
            "/rest/api/3/component/1",
            "/rest/api/3/issue/PROJ-1/comment/1",
            "/rest/api/3/issue/PROJ-1/worklog/1",
            "/rest/api/3/attachment/1",
            "/rest/api/3/issue/PROJ-1/remotelink/1",
            "/rest/api/3/issueLink/1",
        ] {
            serve(&server, route, bare.clone()).await;
        }
        serve(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/2",
            serde_json::json!({"id": 2, "object": {"url": "https://example.com/x"}}),
        )
        .await;
        serve(
            &server,
            "/rest/api/3/component/2",
            serde_json::json!({"id": "2", "name": "Backend"}),
        )
        .await;
        let client = mock_client(&server.uri());

        assert_eq!(
            client.version_delete_target("1").await.unwrap().name,
            "version 1"
        );
        assert_eq!(
            client.component_delete_target("1").await.unwrap().name,
            "component 1"
        );
        assert_eq!(
            client
                .comment_delete_target("PROJ-1", "1")
                .await
                .unwrap()
                .name,
            "comment 1 on PROJ-1"
        );
        assert_eq!(
            client
                .worklog_delete_target("PROJ-1", "1")
                .await
                .unwrap()
                .name,
            "worklog 1 on PROJ-1"
        );
        assert_eq!(
            client.attachment_delete_target("1").await.unwrap(),
            "attachment 1"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "1")
                .await
                .unwrap()
                .name,
            "remote link 1 on PROJ-1"
        );
        assert_eq!(
            client.issue_link_delete_target("1").await.unwrap(),
            "link 1"
        );
        assert_eq!(
            client
                .remote_link_delete_target("PROJ-1", "2")
                .await
                .unwrap()
                .name,
            "remote link 2 on PROJ-1 (https://example.com/x)"
        );
        assert_eq!(
            client.component_delete_target("2").await.unwrap().name,
            "component 2 (Backend)"
        );
    }

    #[tokio::test]
    async fn a_missing_target_says_it_does_not_exist() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"errorMessages": ["Not here"]})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());

        let cases = [
            (
                client.version_delete_target("99999").await.map(drop),
                "Version 99999 does not exist",
            ),
            (
                client.component_delete_target("99999").await.map(drop),
                "Component 99999 does not exist",
            ),
            (
                client
                    .comment_delete_target("PROJ-1", "99999")
                    .await
                    .map(drop),
                "Comment 99999 on PROJ-1 does not exist",
            ),
            (
                client
                    .worklog_delete_target("PROJ-1", "99999")
                    .await
                    .map(drop),
                "Worklog 99999 on PROJ-1 does not exist",
            ),
            (
                client.attachment_delete_target("99999").await.map(drop),
                "Attachment 99999 does not exist",
            ),
            (
                client
                    .remote_link_delete_target("PROJ-1", "99999")
                    .await
                    .map(drop),
                "Remote link 99999 on PROJ-1 does not exist",
            ),
            (
                client.issue_link_delete_target("99999").await.map(drop),
                "Link 99999 does not exist",
            ),
            (
                client.filter_delete_target("99999").await.map(drop),
                "Filter 99999 does not exist",
            ),
            (
                client.sprint_delete_target(99999).await.map(drop),
                "Sprint 99999 does not exist",
            ),
        ];
        for (result, expected) in cases {
            let err = result.unwrap_err();
            assert!(
                err.to_string().starts_with(expected),
                "{expected:?} not in {err}"
            );
            assert!(
                err.to_string().ends_with("so nothing was deleted")
                    || err.to_string().ends_with("so nothing was removed"),
                "{err}"
            );
            // Jira's own reason stays in the chain.
            assert!(chain(&err).contains("Not here"), "{}", chain(&err));
        }
        // Nothing but the reads went out.
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"));
    }

    /// Only a 404 means missing: another failure is reported as it is.
    #[tokio::test]
    async fn other_failures_are_not_called_missing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client.version_delete_target("1").await.unwrap_err();
        assert!(!err.to_string().contains("does not exist"), "{err}");
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[test]
    fn missing_target_leaves_other_errors_alone() {
        let err = missing_target(anyhow::anyhow!("plain"), "version 1");
        assert_eq!(err.to_string(), "plain");
        assert_eq!(capitalised(""), "");
        assert_eq!(date("2026"), "2026");
    }

    /// A bad ID is refused before any request.
    #[tokio::test]
    async fn an_id_that_is_not_one_path_segment_is_refused() {
        let client = mock_client("http://127.0.0.1:1");
        assert!(client.version_delete_target("a/b").await.is_err());
        assert!(client.component_delete_target("a/b").await.is_err());
        assert!(client.comment_delete_target("PROJ-1", "a/b").await.is_err());
        assert!(client.worklog_delete_target("a/b", "1").await.is_err());
        assert!(client.attachment_delete_target("a/b").await.is_err());
        assert!(client
            .remote_link_delete_target("PROJ-1", "a/b")
            .await
            .is_err());
        assert!(client.issue_link_delete_target("a/b").await.is_err());
    }

    const WATCHERS: &str = "/rest/api/3/issue/PROJ-1/watchers";
    const FRED: &str = "000000000000000000000abc";

    /// Answers `GET .../PROJ-1/watchers` with `watchers` and a `watchCount`.
    async fn serve_watchers(server: &MockServer, watchers: Value, count: u32) {
        serve(
            server,
            WATCHERS,
            serde_json::json!({"watchCount": count, "watchers": watchers}),
        )
        .await;
    }

    #[tokio::test]
    async fn a_watcher_is_named_from_the_list() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": FRED, "displayName": "A User"}]),
            1,
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED} (A User)")));
    }

    #[tokio::test]
    async fn a_watcher_whose_name_is_their_id_is_named_by_it() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": FRED, "displayName": FRED}]),
            1,
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED}")));
    }

    /// A complete list without the user says there is nothing to remove.
    #[tokio::test]
    async fn a_user_who_is_not_watching_has_nothing_to_remove() {
        let server = MockServer::start().await;
        serve_watchers(
            &server,
            serde_json::json!([{"accountId": "other", "displayName": "B"}]),
            1,
        )
        .await;
        serve(
            &server,
            "/rest/api/3/user",
            serde_json::json!({"accountId": FRED, "displayName": "A"}),
        )
        .await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, None);
    }

    /// A list that shows fewer watchers than there are cannot say, so the
    /// watcher is named by the user given and the removal finds out.
    #[tokio::test]
    async fn a_partial_list_cannot_say_who_is_watching() {
        let server = MockServer::start().await;
        serve_watchers(&server, serde_json::json!([]), 3).await;
        let target = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap();
        assert_eq!(target, Some(format!("watcher {FRED}")));
    }

    /// An account Jira does not know is refused, as its removal is.
    #[tokio::test]
    async fn an_unknown_watcher_account_is_refused() {
        let server = MockServer::start().await;
        serve_watchers(&server, serde_json::json!([]), 0).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Jira found no user"), "{err}");
    }

    #[tokio::test]
    async fn a_watcher_read_on_a_missing_issue_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WATCHERS))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not here"))
            .mount(&server)
            .await;
        let err = mock_client(&server.uri())
            .watcher_removal_target("PROJ-1", FRED)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "Issue PROJ-1 does not exist, or you cannot see it, so nothing was removed"
            ),
            "{err}"
        );
        assert!(chain(&err).contains("Not here"), "{}", chain(&err));
    }

    #[tokio::test]
    async fn a_name_that_cannot_be_a_watcher_is_refused_before_any_read() {
        let client = mock_client("http://127.0.0.1:1");
        let err = client
            .watcher_removal_target("PROJ-1", "Some Name")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not an account ID"), "{err}");
        assert!(client.watcher_removal_target("a/b", FRED).await.is_err());
    }

    #[tokio::test]
    async fn a_vote_is_there_to_withdraw_when_hasvoted_is_set() {
        for has_voted in [true, false] {
            let server = MockServer::start().await;
            serve(
                &server,
                "/rest/api/3/issue/PROJ-1/votes",
                serde_json::json!({"votes": 1, "hasVoted": has_voted}),
            )
            .await;
            let found = mock_client(&server.uri())
                .vote_removal_target("PROJ-1")
                .await
                .unwrap();
            assert_eq!(found, has_voted);
        }
    }

    #[tokio::test]
    async fn a_vote_read_on_a_missing_issue_fails() {
        let server = MockServer::start().await;
        let err = mock_client(&server.uri())
            .vote_removal_target("PROJ-1")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Jira could not read the votes on PROJ-1"),
            "{err:#}"
        );
    }

    /// Reads one kind of target twice, `before` and `after` a question, and
    /// rechecks the second reading against the first.
    async fn asked_then(kind: &str, before: Value, after: Value) -> Result<()> {
        let server = MockServer::start().await;
        let route = match kind {
            "version" => "/rest/api/3/version/1",
            "component" => "/rest/api/3/component/1",
            "comment" => "/rest/api/3/issue/PROJ-1/comment/1",
            "worklog" => "/rest/api/3/issue/PROJ-1/worklog/1",
            "remote link" => "/rest/api/3/issue/PROJ-1/remotelink/1",
            "filter" => "/rest/api/3/filter/1",
            _ => "/rest/agile/1.0/sprint/1",
        };
        crate::test_support::mount_changed_target(&server, route, before, after).await;
        let client = mock_client(&server.uri());
        let read = || async {
            match kind {
                "version" => client.version_delete_target("1").await,
                "component" => client.component_delete_target("1").await,
                "comment" => client.comment_delete_target("PROJ-1", "1").await,
                "worklog" => client.worklog_delete_target("PROJ-1", "1").await,
                "remote link" => client.remote_link_delete_target("PROJ-1", "1").await,
                "filter" => client.filter_delete_target("1").await,
                _ => client.sprint_delete_target(1).await,
            }
        };
        let asked = read().await?;
        asked.recheck(read().await)
    }

    /// `body` with the value at `pointer` replaced by `value`.
    fn with(body: &Value, pointer: &str, value: Value) -> Value {
        let mut body = body.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        body.pointer_mut(parent).unwrap()[key] = value;
        body
    }

    /// One of each kind of target, as Jira answers its read.
    fn each_kind() -> Vec<(&'static str, Value)> {
        let doc = crate::test_support::paragraph_body("Text.");
        vec![
            (
                "version",
                json!({"id": "1", "name": "1.0", "description": "First", "released": false,
                       "archived": false, "overdue": false, "startDate": "2026-11-01",
                       "releaseDate": "2026-11-30"}),
            ),
            (
                "component",
                json!({"id": "1", "name": "Backend", "project": "PROJ", "description": "Core",
                       "lead": {"accountId": "a1", "displayName": "A User"},
                       "assigneeType": "PROJECT_DEFAULT"}),
            ),
            (
                "comment",
                json!({"id": "1", "author": {"displayName": "A User"},
                       "created": "2026-11-01T10:00:00.000+0000", "body": doc,
                       "updated": "2026-11-01T10:00:00.000+0000"}),
            ),
            (
                "worklog",
                json!({"id": "1", "timeSpent": "2h", "timeSpentSeconds": 7200,
                       "started": "2026-11-02T09:00:00.000+0000", "comment": doc}),
            ),
            (
                "remote link",
                json!({"id": 1, "relationship": "relates to",
                       "object": {"url": "https://example.com", "title": "Design",
                       "summary": "Plan", "status": {"resolved": false}}}),
            ),
            (
                "filter",
                json!({"id": "1", "name": "My bugs", "description": "Mine",
                       "jql": "project = PROJ", "favourite": false}),
            ),
            (
                "sprint",
                json!({"id": 1, "name": "Sprint 1", "state": "future", "goal": "Ship",
                       "startDate": "2026-11-02T09:00:00.000Z",
                       "endDate": "2026-11-16T09:00:00.000Z"}),
            ),
        ]
    }

    /// rust-works/jiraiya#728: each thing a person can change of a target
    /// stops its delete, named in the refusal.
    #[tokio::test]
    async fn a_target_changed_while_asked_is_not_deleted() {
        let kinds = each_kind();
        let of = |kind: &str| kinds.iter().find(|(k, _)| *k == kind).unwrap().1.clone();
        let doc = crate::test_support::paragraph_body("Edited.");
        let cases = [
            ("version", "/name", json!("2.0"), "its name"),
            (
                "version",
                "/description",
                json!("Second"),
                "its description",
            ),
            (
                "version",
                "/released",
                json!(true),
                "whether it is released",
            ),
            (
                "version",
                "/archived",
                json!(true),
                "whether it is archived",
            ),
            (
                "version",
                "/startDate",
                json!("2026-11-05"),
                "its start date",
            ),
            ("version", "/releaseDate", Value::Null, "its release date"),
            ("component", "/name", json!("Frontend"), "its name"),
            ("component", "/lead/accountId", json!("b2"), "its lead"),
            (
                "component",
                "/assigneeType",
                json!("UNASSIGNED"),
                "its default assignee",
            ),
            ("component", "/description", Value::Null, "its description"),
            ("comment", "/body", doc.clone(), "its body"),
            (
                "worklog",
                "/timeSpentSeconds",
                json!(3600),
                "its time spent",
            ),
            (
                "worklog",
                "/started",
                json!("2026-11-03T09:00:00.000+0000"),
                "its start time",
            ),
            ("worklog", "/comment", doc, "its comment"),
            ("remote link", "/object/title", json!("Spec"), "its title"),
            (
                "remote link",
                "/object/url",
                json!("https://example.org"),
                "its URL",
            ),
            (
                "remote link",
                "/object/summary",
                json!("Other"),
                "its summary",
            ),
            ("filter", "/name", json!("Theirs"), "its name"),
            ("filter", "/description", json!("Ours"), "its description"),
            ("filter", "/jql", json!("project = OTHER"), "its JQL"),
            ("sprint", "/name", json!("Sprint 2"), "its name"),
            ("sprint", "/state", json!("active"), "its state"),
            ("sprint", "/goal", json!("Rest"), "its goal"),
            (
                "sprint",
                "/startDate",
                json!("2026-11-03T09:00:00.000Z"),
                "its start date",
            ),
            (
                "sprint",
                "/endDate",
                json!("2026-11-17T09:00:00.000Z"),
                "its end date",
            ),
            (
                "remote link",
                "/relationship",
                json!("blocks"),
                "its relationship",
            ),
        ];
        for (kind, pointer, value, named) in cases {
            let before = of(kind);
            let after = with(&before, pointer, value);
            let err = asked_then(kind, before, after)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!(
                    " was not deleted: {named} changed while you were asked"
                )),
                "{kind} {pointer}: {err}"
            );
            assert!(
                err.ends_with(&format!(
                    "Nothing was deleted: look at the {kind}, then run the command again"
                )),
                "{err}"
            );
        }
    }

    /// Every change is named, both readings of a time spent once, and a new
    /// name is shown.
    #[tokio::test]
    async fn a_refusal_names_every_change_and_the_new_name() {
        let before = json!({"id": 1, "name": "Sprint 1", "state": "future", "goal": "Ship"});
        let after = json!({"id": 1, "name": "Sprint 2", "state": "active", "goal": "Rest"});
        let err = asked_then("sprint", before, after).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Sprint 1 was not deleted: its name, its state and its goal changed while you were \
             asked, and a delete cannot be undone. It is now sprint 1 (Sprint 2, active). \
             Nothing was deleted: look at the sprint, then run the command again"
        );
        let before = json!({"id": "1", "timeSpent": "2h", "timeSpentSeconds": 7200});
        let after = json!({"id": "1", "timeSpent": "3h", "timeSpentSeconds": 10800});
        let err = asked_then("worklog", before, after).await.unwrap_err();
        assert!(
            err.to_string().starts_with(
                "Worklog 1 on PROJ-1 was not deleted: its time spent changed while you were \
                 asked"
            ),
            "{err}"
        );
    }

    /// What Jira computes or an integration keeps up to date stops nothing,
    /// and neither does a `localId` filled into a body.
    #[tokio::test]
    async fn what_nobody_wrote_into_a_target_does_not_stop_its_delete() {
        let kinds = each_kind();
        let of = |kind: &str| kinds.iter().find(|(k, _)| *k == kind).unwrap().1.clone();
        for (kind, before) in &kinds {
            asked_then(kind, before.clone(), before.clone())
                .await
                .unwrap();
        }
        let mut filled = of("comment")["body"].clone();
        filled["content"][0]["attrs"] = json!({"localId": ""});
        for (kind, pointer, value) in [
            ("version", "/overdue", json!(true)),
            ("comment", "/updated", json!("2026-11-02T10:00:00.000+0000")),
            ("comment", "/body", filled),
            ("remote link", "/object/status", json!({"resolved": true})),
            ("filter", "/favourite", json!(true)),
            ("component", "/lead/displayName", json!("Renamed User")),
        ] {
            let before = of(kind);
            let after = with(&before, pointer, value);
            asked_then(kind, before, after).await.unwrap();
        }
    }

    /// A target that cannot be read after the answer is not deleted.
    #[tokio::test]
    async fn a_target_that_cannot_be_read_again_is_not_deleted() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "1"})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let asked = client.version_delete_target("1").await.unwrap();
        let err = asked
            .recheck(client.version_delete_target("1").await)
            .unwrap_err();
        let err = chain(&err);
        assert!(
            err.starts_with(&format!(
                "{UNREAD_AFTER_ANSWER}: Version 1 does not exist, or you cannot see it"
            )),
            "{err}"
        );
    }

    /// Issue PROJ-1 as read, under `key`, titled `summary` with the sub-tasks
    /// `subtasks`.
    fn issue_read(key: &str, summary: &str, subtasks: &[(&str, &str)]) -> Value {
        let subtasks: Vec<Value> = subtasks
            .iter()
            .map(|(key, summary)| json!({"key": key, "fields": {"summary": summary}}))
            .collect();
        json!({"key": key, "fields": {"summary": summary, "subtasks": subtasks}})
    }

    /// Asks about issue PROJ-1 read as `before` and rechecks it as `after`.
    async fn issue_asked_then(before: Value, after: Value) -> Result<IssueDeleteTarget> {
        let server = MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/issue/PROJ-1",
            before,
            after,
        )
        .await;
        let client = mock_client(&server.uri());
        let asked = client
            .issue_delete_target("PROJ-1", true, "--delete-subtasks")
            .await
            .unwrap();
        client.recheck_issue_delete("PROJ-1", &asked).await
    }

    /// rust-works/jiraiya#727: an issue that gained a sub-task, moved, or
    /// whose summary or a sub-task's changed, is not deleted.
    #[tokio::test]
    async fn an_issue_changed_while_asked_is_not_deleted() {
        let before = issue_read("PROJ-1", "Parent", &[("PROJ-2", "First")]);
        for (after, change) in [
            (
                issue_read(
                    "PROJ-1",
                    "Parent",
                    &[("PROJ-2", "First"), ("PROJ-9", "Late")],
                ),
                "a sub-task was added: PROJ-9 (Late)",
            ),
            (
                issue_read("PROJ-1", "Parent", &[("PROJ-8", "A"), ("PROJ-9", "B")]),
                "2 sub-tasks were added: PROJ-8 (A), PROJ-9 (B)",
            ),
            (
                issue_read("PROJ-1", "Other", &[("PROJ-2", "First")]),
                "its summary changed (now \"Other\")",
            ),
            (
                issue_read("PROJ-1", "Parent", &[("PROJ-2", "Second")]),
                "the summary of sub-task PROJ-2 changed (now \"Second\")",
            ),
            (
                issue_read("DEST-1", "Parent", &[("DEST-2", "First")]),
                "it moved, and is now DEST-1",
            ),
        ] {
            let err = issue_asked_then(before.clone(), after)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "PROJ-1 was not deleted: while you were asked, {change}. A deleted issue \
                     cannot be restored, so nothing was deleted: look at the issue, then run \
                     the command again"
                )
            );
        }
    }

    /// A sub-task that is gone leaves less to delete, and the issue is
    /// returned as it is now.
    #[tokio::test]
    async fn an_issue_that_lost_a_sub_task_is_returned_as_it_is_now() {
        let before = issue_read("PROJ-1", "Parent", &[("PROJ-2", "A"), ("PROJ-3", "B")]);
        let after = issue_read("PROJ-1", "Parent", &[("PROJ-3", "B")]);
        let now = issue_asked_then(before, after).await.unwrap();
        assert_eq!(now.subtasks.unwrap().count, "1 sub-task");
    }

    #[tokio::test]
    async fn an_issue_that_cannot_be_read_again_is_not_deleted() {
        for (status, expected) in [(404, "Issue PROJ-1 does not exist"), (400, "HTTP 400")] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(issue_read(
                    "PROJ-1",
                    "P",
                    &[],
                )))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let client = mock_client(&server.uri());
            let asked = client
                .issue_delete_target("PROJ-1", false, "--delete-subtasks")
                .await
                .unwrap();
            let err = chain(
                &client
                    .recheck_issue_delete("PROJ-1", &asked)
                    .await
                    .unwrap_err(),
            );
            assert!(err.starts_with(UNREAD_AFTER_ANSWER), "{err}");
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn long_lists_of_changes_are_counted_past_the_first_ten() {
        let items: Vec<String> = (1..=12).map(|n| n.to_string()).collect();
        assert_eq!(
            added_subtasks(&items).unwrap(),
            "12 sub-tasks were added: 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 2 more"
        );
        assert_eq!(
            listed_changes(&items),
            "1; 2; 3; 4; 5; 6; 7; 8; 9; 10; and 2 more changes"
        );
        assert_eq!(added_subtasks(&[]), None);
    }

    #[test]
    fn named_version_handles_present_and_blank_names() {
        assert_eq!(named_version("10001", "1.1"), "version 10001 (1.1)");
        assert_eq!(named_version("10001", "  "), "version 10001");
    }

    #[tokio::test]
    async fn version_merge_target_and_recheck_report_merge_wording() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "10000", "name": "1.0", "released": false})),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "10000", "name": "2.0", "released": true})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let asked = client.version_merge_target("10000").await.unwrap();
        assert_eq!(asked.name, "version 10000 (1.0)");
        // Unchanged recheck passes.
        asked
            .recheck_merge(client.version_merge_target("10000").await)
            .unwrap();
        // Changed recheck reports merge wording.
        let err = asked
            .recheck_merge(client.version_merge_target("10000").await)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Version 10000 was not merged: its name and whether it is released changed while you \
             were asked, and a merge cannot be undone. It is now version 10000 (2.0). Nothing was \
             merged: look at the version, then run the command again"
        );
        // Missing version on merge target read reports `nothing was merged`.
        let missing = chain(&client.version_merge_target("99999").await.unwrap_err());
        assert!(
            missing.starts_with(
                "Version 99999 does not exist, or you cannot see it, so nothing was merged"
            ),
            "{missing}"
        );
        // Failed recheck reports merge wording.
        let unread = chain(
            &asked
                .recheck_merge(client.version_merge_target("99999").await)
                .unwrap_err(),
        );
        assert!(
            unread.starts_with("Nothing was merged: the read made again after your answer failed"),
            "{unread}"
        );
    }
}
