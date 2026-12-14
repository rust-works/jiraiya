//! Archiving and unarchiving Jira Cloud issues, and exporting the archived ones
//! (rust-works/jiraiya#770):
//! - `PUT /rest/api/3/issue/archive`, up to 1,000 issues by key or ID
//! - `POST /rest/api/3/issue/archive`, up to 100,000 issues by JQL, as a task
//! - `PUT /rest/api/3/issue/unarchive`, up to 1,000 issues by key or ID
//! - `PUT /rest/api/3/issues/archive/export`, which emails a CSV file
//! - `GET /rest/api/3/task/{taskId}`, how a task of the two above went
//!
//! Atlassian marks these experimental and offers archiving on Premium and
//! Enterprise plans only. They are built from the published `OpenAPI` document
//! and tested against mocks; none has been run against a site.
//!
//! The two requests by key answer at once, and an answer of success can still
//! name issues that were not changed ([`IssueArchiveReport`]). The request by
//! JQL and the export only start a task, so neither says anything was done.
//!
//! Server and Data Center archive through requests of other shapes, so a
//! personal access token is refused before anything is sent.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::account_id::ACCOUNT_ID_FORMS;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk::{describe_keys, issue_count};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;
use crate::utils::terminal;

/// The most issues one archive or unarchive by key or ID takes.
pub const MAX_ARCHIVE_ISSUES: usize = 1000;

/// The most issues one archive by JQL takes.
pub const MAX_ARCHIVE_JQL_ISSUES: u64 = 100_000;

/// How many of the issues a query matches are named before archiving them.
const SAMPLE: u32 = 10;

/// What a request by key or ID does to the issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveAction {
    /// Takes them out of use.
    Archive,
    /// Brings them back.
    Unarchive,
}

impl ArchiveAction {
    /// `archive` or `unarchive`.
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
        }
    }

    /// `archived` or `unarchived`.
    pub const fn done(self) -> &'static str {
        match self {
            Self::Archive => "archived",
            Self::Unarchive => "unarchived",
        }
    }

    /// The end of the path under `/rest/api/3/`.
    const fn path(self) -> &'static str {
        match self {
            Self::Archive => "issue/archive",
            Self::Unarchive => "issue/unarchive",
        }
    }
}

/// An archive or unarchive of named issues that may go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueArchivePlan {
    /// What to do.
    pub action: ArchiveAction,
    /// The keys or IDs sent, each once.
    pub keys: Vec<String>,
    /// The request's path.
    pub path: String,
    /// The request's body.
    pub body: Value,
}

impl IssueArchivePlan {
    /// `archive 2 issues (A-1, A-2), each with its sub-tasks`.
    pub fn summary(&self) -> String {
        format!(
            "{} {} ({}), each with its sub-tasks",
            self.action.verb(),
            issue_count(self.keys.len()),
            terminal::line(&describe_keys(&self.keys))
        )
    }
}

/// The issues Jira did not change for one reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveFailure {
    /// Jira's name for the reason, such as `issuesNotFound`.
    pub reason: String,
    /// Jira's sentence for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// How many issues Jira counts under it.
    pub count: u64,
    /// The issues Jira names under it.
    pub issues: Vec<String>,
}

/// What Jira says an archive or unarchive did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueArchiveReport {
    /// How many issues were changed, sub-tasks included, when Jira says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<u64>,
    /// The issues that were not changed, by reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<ArchiveFailure>,
}

#[derive(Debug, Deserialize)]
struct ReportRaw {
    #[serde(rename = "numberOfIssuesUpdated", default)]
    updated: Option<u64>,
    // A map, not the spec's five fields, so that a reason Atlassian adds is
    // reported rather than dropped.
    #[serde(default)]
    errors: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Default, Deserialize)]
struct FailureRaw {
    #[serde(default)]
    count: Option<u64>,
    #[serde(rename = "issueIdsOrKeys", default)]
    issues: Vec<String>,
    #[serde(default)]
    message: Option<String>,
}

impl From<ReportRaw> for IssueArchiveReport {
    fn from(raw: ReportRaw) -> Self {
        let failures = raw
            .errors
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(reason, value)| {
                let entry: FailureRaw =
                    serde_json::from_value(value.clone()).unwrap_or_else(|_| FailureRaw {
                        message: Some(value.to_string()),
                        count: None,
                        issues: Vec::new(),
                    });
                let listed = entry.issues.len() as u64;
                let count = entry.count.unwrap_or(listed).max(listed);
                // An entry that names and counts nothing is no failure.
                (count > 0 || entry.message.is_some() && entry.count.is_none()).then_some(
                    ArchiveFailure {
                        reason,
                        message: entry.message,
                        count,
                        issues: entry.issues,
                    },
                )
            })
            .collect();
        Self {
            updated: raw.updated,
            failures,
        }
    }
}

impl IssueArchiveReport {
    /// The report as lines: what was changed, then each reason something was
    /// not.
    pub fn text(&self, action: ArchiveAction) -> String {
        let mut text = self.updated.map_or_else(
            || format!("Jira did not say how many issues were {}.\n", action.done()),
            |updated| {
                format!(
                    "Jira {} {}, sub-tasks included.\n",
                    action.done(),
                    issue_count(usize::try_from(updated).unwrap_or(usize::MAX))
                )
            },
        );
        for failure in &self.failures {
            let why = failure.message.as_deref().unwrap_or(&failure.reason);
            text.push_str(&format!(
                "  Not {} ({}): {}{}{}\n",
                action.done(),
                failure.count,
                terminal::line(why),
                if failure.issues.is_empty() { "" } else { " " },
                terminal::line(&failure.issues.join(", ")),
            ));
        }
        text
    }

    /// Why the request did not fully do what was asked, when it did not.
    /// `requested` is how many issues were named, for a request by key.
    pub fn problem(&self, action: ArchiveAction, requested: Option<usize>) -> Option<String> {
        let done = action.done();
        if !self.failures.is_empty() {
            return Some(format!(
                "Jira did not {} every issue: see the reasons above",
                action.verb()
            ));
        }
        let Some(updated) = self.updated else {
            return Some(format!(
                "Jira answered with success without saying how many issues were {done}; check \
                 the issues in Jira"
            ));
        };
        let requested = requested? as u64;
        // Sub-tasks are counted too, so only a shortfall tells anything.
        (updated < requested).then(|| {
            format!(
                "Jira {done} {updated} of the {requested} issues named and gave no reason for \
                 the rest; check them in Jira"
            )
        })
    }
}

/// An archive by JQL that may go ahead, with what the query reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JqlArchivePlan {
    /// The query.
    pub jql: String,
    /// Jira's estimate of how many issues it matches.
    pub count: u64,
    /// The first of them, as key and summary.
    pub sample: Vec<(String, String)>,
    /// The keys of every issue the search returned for the query, when it
    /// read them all and they are at most [`MAX_ARCHIVE_ISSUES`]; otherwise
    /// only the count can say whether the matches have changed.
    pub matched: Option<BTreeSet<String>>,
    /// The request's path.
    pub path: String,
    /// The request's body.
    pub body: Value,
}

impl JqlArchivePlan {
    /// What the query reaches: the count and the first issues.
    pub fn reach(&self) -> String {
        let mut text = format!(
            "The query matches about {} that you can see (Jira's estimate); their sub-tasks are \
             archived with them.",
            issue_count(usize::try_from(self.count).unwrap_or(usize::MAX))
        );
        for (key, summary) in &self.sample {
            text.push_str(&format!(
                "\n  {} {}",
                terminal::line(key),
                terminal::line(summary)
            ));
        }
        let more = self.count.saturating_sub(self.sample.len() as u64);
        if more > 0 {
            text.push_str(&format!("\n  ... and about {more} more"));
        }
        text
    }
}

/// A task Jira started, which has done nothing that is known yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveTaskSubmitted {
    /// The task's ID, which `jira archive-status` takes.
    pub task_id: String,
}

/// What is said of a finished task that reports no count.
pub const UNREPORTED: &str =
    "The task finished. jiraiya finds no count of issues in what it reports, so check the \
     outcome in Jira (or, for an export, your email).";

/// A task as `GET /rest/api/3/task/{taskId}` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveTask {
    /// [`UNREPORTED`], for a finished task that reports no count. It is first
    /// so that a shortened answer keeps it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    /// The task's ID.
    pub task_id: String,
    /// `ENQUEUED`, `RUNNING`, `COMPLETE`, `FAILED`, `CANCEL_REQUESTED`,
    /// `CANCELLED` or `DEAD`.
    pub status: String,
    /// Progress as a percentage.
    pub progress_percent: u64,
    /// What Jira says about the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What an archive task reports it did, when its result has that shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<IssueArchiveReport>,
    /// The task's result as sent. Atlassian documents no shape for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct TaskRaw {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    progress: Option<u64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    result: Option<Value>,
}

/// The report in a task's `result`, which may be the object or its text, when
/// it has a count or errors.
fn report_in(result: &Value) -> Option<IssueArchiveReport> {
    let parsed;
    let value = match result {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            &parsed
        }
        other => other,
    };
    let raw: ReportRaw = serde_json::from_value(value.clone()).ok()?;
    (raw.updated.is_some() || raw.errors.as_ref().is_some_and(|e| !e.is_empty()))
        .then(|| raw.into())
}

impl ArchiveTask {
    /// Whether the task has stopped running, successfully or not.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status.as_str(),
            "COMPLETE" | "FAILED" | "CANCELLED" | "DEAD"
        )
    }

    /// The task as lines.
    pub fn text(&self) -> String {
        let mut text = format!(
            "Task {}: {}, {}%.\n",
            terminal::line(&self.task_id),
            terminal::line(&self.status),
            self.progress_percent
        );
        if let Some(message) = &self.message {
            text.push_str(&format!("  {}\n", terminal::line(message)));
        }
        match (&self.report, &self.result) {
            (Some(report), _) => text.push_str(&report.text(ArchiveAction::Archive)),
            (None, Some(result)) => {
                text.push_str(&format!(
                    "  Result: {}\n",
                    terminal::line(&result.to_string())
                ));
            }
            (None, None) => {}
        }
        if let Some(note) = self.note {
            text.push_str(note);
            text.push('\n');
        }
        text
    }

    /// Why a finished task did not fully succeed, when it did not.
    pub fn problem(&self) -> Option<String> {
        if !self.is_finished() {
            return None;
        }
        if self.status != "COMPLETE" {
            return Some(format!(
                "Task {} ended with status {}; an archiving task may have changed some issues \
                 all the same",
                self.task_id, self.status
            ));
        }
        let report = self.report.as_ref()?;
        if !report.failures.is_empty() {
            return Some(format!("Task {} did not archive every issue", self.task_id));
        }
        // A report that counts nothing archived is not a success.
        (report.updated.unwrap_or_default() == 0).then(|| {
            format!(
                "Task {} finished without reporting that any issue was archived; check the \
                 issues in Jira",
                self.task_id
            )
        })
    }
}

/// Which archived issues to export. `None` does not filter; an empty list is
/// refused, as it would read as no filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchivedIssueFilters {
    /// Project keys.
    pub projects: Option<Vec<String>>,
    /// Account IDs of who archived them.
    pub archived_by: Option<Vec<String>>,
    /// Account IDs of the reporters.
    pub reporters: Option<Vec<String>>,
    /// Issue type IDs.
    pub issue_types: Option<Vec<String>>,
    /// Archived after this date (`YYYY-MM-DD`); needs `archived_before`.
    pub archived_after: Option<String>,
    /// Archived before this date; needs `archived_after`.
    pub archived_before: Option<String>,
}

/// An export that may be asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchivedExportPlan {
    /// The dates asked for, when they are.
    dates: Option<(String, String)>,
    /// The request's path.
    pub path: String,
    /// The request's body.
    pub body: Value,
}

impl ArchivedExportPlan {
    /// `export every archived issue on the site`, or those the filters match.
    pub fn summary(&self) -> String {
        if self.body.as_object().is_some_and(serde_json::Map::is_empty) {
            "export every archived issue on the site (Jira's limit is 1,000,000)".to_string()
        } else {
            format!(
                "export the archived issues matching {}",
                terminal::line(&self.body.to_string())
            )
        }
    }
}

/// An export Jira accepted. No file exists yet, and none is ever written by
/// jiraiya.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchivedExportSubmitted {
    /// The task's ID.
    pub task_id: String,
    /// The task's status when it was accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The filters as Jira echoes them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters_read: Option<String>,
    /// A link to the file, should Jira give one here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_url: Option<String>,
    /// What to look at in the file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// How the file of an export reaches the user.
pub const EXPORT_DELIVERY: &str =
    "No file has been written. When the export is ready, Jira emails a link to download the CSV \
     file to the address of the account that asked for it.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportRaw {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    payload: Option<String>,
    #[serde(default)]
    file_url: Option<String>,
}

/// The issue keys or IDs of `keys`, trimmed, each once.
///
/// # Errors
///
/// When there are none, one is blank (such as an unset shell variable), or
/// there are more than [`MAX_ARCHIVE_ISSUES`].
fn archive_keys(keys: &[String], action: ArchiveAction) -> Result<Vec<String>> {
    let verb = action.verb();
    if keys.is_empty() {
        bail!("Name the issues to {verb}: no key or ID was given, so nothing was sent");
    }
    if keys.iter().any(|key| key.trim().is_empty()) {
        bail!("An issue key or ID is blank, so nothing was sent");
    }
    let mut seen = HashSet::new();
    let keys: Vec<String> = keys
        .iter()
        .map(|key| key.trim())
        .filter(|key| seen.insert(key.to_ascii_uppercase()))
        .map(str::to_string)
        .collect();
    if keys.len() > MAX_ARCHIVE_ISSUES {
        bail!(
            "{} issues were named; Jira takes at most {MAX_ARCHIVE_ISSUES} in one request, so \
             nothing was sent",
            keys.len()
        );
    }
    Ok(keys)
}

/// The values of a filter list, trimmed; `None` when the filter is not used.
fn filter_values(what: &str, values: Option<&[String]>) -> Result<Option<Vec<String>>> {
    let Some(values) = values else {
        return Ok(None);
    };
    if values.is_empty() || values.iter().any(|value| value.trim().is_empty()) {
        bail!(
            "The {what} filter is empty or holds a blank value, so nothing was sent; leave it \
             out to not filter by it"
        );
    }
    Ok(Some(values.iter().map(|v| v.trim().to_string()).collect()))
}

/// The date of `what`, as `YYYY-MM-DD`.
fn filter_date(what: &str, value: &str) -> Result<jiff::civil::Date> {
    let value = value.trim();
    value
        .parse::<jiff::civil::Date>()
        .ok()
        .filter(|date| date.to_string() == value)
        .with_context(|| format!("{what} {value:?} is not a date written YYYY-MM-DD"))
}

impl AtlassianClient {
    fn require_cloud_archiving(&self, what: &'static str) -> Result<()> {
        self.require_jira_cloud(what, ServerDcGap::Archiving)
    }

    /// Builds the request that would archive or unarchive `keys`.
    ///
    /// # Errors
    ///
    /// When `keys` is empty, holds a blank one or too many.
    pub(crate) fn plan_issue_archive(
        &self,
        action: ArchiveAction,
        keys: &[String],
    ) -> Result<IssueArchivePlan> {
        self.require_cloud_archiving("Archiving or unarchiving issues")?;
        let keys = archive_keys(keys, action)?;
        Ok(IssueArchivePlan {
            action,
            path: self.jira_api_path(action.path()),
            body: serde_json::json!({ "issueIdsOrKeys": keys }),
            keys,
        })
    }

    /// Sends the `PUT` of `plan`.
    ///
    /// # Errors
    ///
    /// When the request fails. Jira also answers with success for a request it
    /// only partly carried out: see [`IssueArchiveReport::problem`].
    pub(crate) async fn send_issue_archive(
        &self,
        plan: &IssueArchivePlan,
    ) -> Result<IssueArchiveReport> {
        let url = self.jira_api_url(plan.action.path());
        let write = Create::new(
            format!("The issues may have been {}", plan.action.done()),
            "them in Jira",
        );
        let response = self
            .put_json(&url, &plan.body)
            .await
            .map_err(|error| write.send_failed(error))?;
        let response = Self::ensure_created(response, &write).await?;
        let raw: ReportRaw = Self::parse_created(
            response,
            "Failed to parse the JIRA archive response",
            &write,
        )
        .await?;
        Ok(raw.into())
    }

    /// Counts what `jql` matches and reads its first issues, then builds the
    /// request that would archive them. With `every_key`, reads up to
    /// [`MAX_ARCHIVE_ISSUES`] matches, so that two plans can be compared issue
    /// by issue.
    ///
    /// # Errors
    ///
    /// When the query is blank, rejected (Jira counts no unbounded query),
    /// matches nothing, or matches more than [`MAX_ARCHIVE_JQL_ISSUES`].
    pub(crate) async fn plan_jql_archive(
        &self,
        jql: &str,
        every_key: bool,
    ) -> Result<JqlArchivePlan> {
        self.require_cloud_archiving("Archiving issues")?;
        let jql = jql.trim();
        if jql.is_empty() {
            bail!("The JQL query is blank, so nothing was sent");
        }
        // The search first: it is what a cancelled call is still paging.
        // One more than can be compared, to tell when there are too many.
        let limit = if every_key {
            MAX_ARCHIVE_ISSUES as u32 + 1
        } else {
            SAMPLE
        };
        let found = self
            .search_issues(jql, limit, &[])
            .await
            .context("Could not read what the query matches, so nothing was archived")?;
        let read = found.issues.len();
        let matched = (!found.has_more && read <= MAX_ARCHIVE_ISSUES)
            .then(|| found.issues.iter().map(|issue| issue.key.clone()).collect());
        let sample: Vec<(String, String)> = found
            .issues
            .into_iter()
            .take(SAMPLE as usize)
            .map(|issue| (issue.key, issue.summary))
            .collect();
        let counted = self
            .count_issues(jql)
            .await
            .context("Could not count what the query matches, so nothing was archived")?;
        // The count is an estimate that can lag behind the search.
        let count = counted.count.max(read as u64);
        if count == 0 {
            bail!("The query matches no issues you can see, so nothing was archived: {jql}");
        }
        if count > MAX_ARCHIVE_JQL_ISSUES {
            bail!(
                "The query matches about {count} issues; Jira archives at most \
                 {MAX_ARCHIVE_JQL_ISSUES} in one request, so nothing was archived. Narrow the \
                 query"
            );
        }
        Ok(JqlArchivePlan {
            path: self.jira_api_path("issue/archive"),
            body: serde_json::json!({ "jql": jql }),
            jql: jql.to_string(),
            count,
            sample,
            matched,
        })
    }

    /// Sends the `POST` of `plan`, which starts a task.
    ///
    /// # Errors
    ///
    /// When the request fails or its answer names no task.
    pub(crate) async fn send_jql_archive(
        &self,
        plan: &JqlArchivePlan,
    ) -> Result<ArchiveTaskSubmitted> {
        let url = self.jira_api_url("issue/archive");
        let write = Create::new(
            "The archiving of the query's issues may have been started",
            "with the same query and a dry run, which no longer counts archived issues",
        );
        let response = self.post_create(&url, &plan.body, &write).await?;
        let response = Self::ensure_created(response, &write).await?;
        let body = response
            .text()
            .await
            .context("Failed to read the JIRA archive response")
            .map_err(|error| write.response_unread(error))?;
        // The answer is the task's URL, as a JSON string.
        let location = serde_json::from_str::<String>(&body).unwrap_or(body);
        let task_id = location
            .trim()
            .trim_end_matches('/')
            .rsplit_once("/task/")
            .map(|(_, id)| id)
            .filter(|id| {
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            .map(str::to_string)
            .with_context(|| {
                format!(
                    "Jira accepted the request but its answer names no task, so how it goes \
                     cannot be followed: {:?}",
                    terminal::line(&location)
                )
            })?;
        Ok(ArchiveTaskSubmitted { task_id })
    }

    /// Reads a task, `GET /rest/api/3/task/{taskId}`.
    ///
    /// # Errors
    ///
    /// When the task ID is blank or the request fails.
    pub(crate) async fn archive_task(&self, task_id: &str) -> Result<ArchiveTask> {
        self.require_cloud_archiving("Reading an archiving task")?;
        let task_id = task_id.trim();
        if task_id.is_empty() {
            bail!("The task ID is blank");
        }
        let url = self.jira_api_url(&format!("task/{}", path_segment("task ID", task_id)?));
        let response = self.get_json(&url).await?;
        let raw: TaskRaw = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse the JIRA task response",
        )
        .await?;
        let result = raw.result.filter(|result| !result.is_null());
        let status = raw.status.unwrap_or_default();
        let report = result.as_ref().and_then(report_in);
        Ok(ArchiveTask {
            note: (status == "COMPLETE" && report.is_none()).then_some(UNREPORTED),
            task_id: raw.id.unwrap_or_else(|| task_id.to_string()),
            status,
            progress_percent: raw.progress.unwrap_or_default(),
            message: raw.message.filter(|message| !message.is_empty()),
            report,
            result,
        })
    }

    /// Polls `task_id` every `interval` until it finishes.
    ///
    /// # Errors
    ///
    /// When a request fails, or the task is still running after `timeout`.
    pub(crate) async fn wait_for_archive_task(
        &self,
        task_id: &str,
        interval: Duration,
        timeout: Duration,
    ) -> Result<ArchiveTask> {
        let check =
            format!("check it with `jira archive-status {task_id}` (MCP: `jira_archive_status`)");
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let task = self.archive_task(task_id).await.with_context(|| {
                format!("Task {task_id} was started but could not be read; {check}")
            })?;
            if task.is_finished() {
                return Ok(task);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "Task {task_id} has not finished after {} s (status {}, {}%); {check}",
                    timeout.as_secs(),
                    task.status,
                    task.progress_percent
                );
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// Builds the request that would export the archived issues `filters`
    /// match.
    ///
    /// # Errors
    ///
    /// When a filter is empty, blank or not of its kind.
    pub(crate) fn plan_archived_export(
        &self,
        filters: &ArchivedIssueFilters,
    ) -> Result<ArchivedExportPlan> {
        self.require_cloud_archiving("Exporting archived issues")?;
        let mut body = serde_json::Map::new();
        if let Some(projects) = filter_values("project", filters.projects.as_deref())? {
            body.insert("projects".to_string(), projects.into());
        }
        for (field, what, values) in [
            ("archivedBy", "archived-by", &filters.archived_by),
            ("reporters", "reporter", &filters.reporters),
        ] {
            if let Some(ids) = filter_values(what, values.as_deref())? {
                if let Some(other) = ids.iter().find(|id| !self.could_name_a_user(id)) {
                    bail!(
                        "The {what} value {other:?} is not an account ID: {ACCOUNT_ID_FORMS}. \
                         `jira user search` (MCP: `jira_user_search`) finds a user's."
                    );
                }
                body.insert(field.to_string(), ids.into());
            }
        }
        if let Some(types) = filter_values("issue type", filters.issue_types.as_deref())? {
            if let Some(other) = types
                .iter()
                .find(|t| !t.bytes().all(|b| b.is_ascii_digit()))
            {
                bail!(
                    "The issue type {other:?} is not an ID: this export filters by issue type ID \
                     (`jira project issue-types` shows them)"
                );
            }
            body.insert("issueTypes".to_string(), types.into());
        }
        let dates = match (&filters.archived_after, &filters.archived_before) {
            (None, None) => None,
            (Some(after), Some(before)) => {
                let after = filter_date("The archived-after date", after)?;
                let before = filter_date("The archived-before date", before)?;
                if after > before {
                    bail!("The archived-after date {after} is later than {before}");
                }
                let (after, before) = (after.to_string(), before.to_string());
                body.insert(
                    "archivedDateRange".to_string(),
                    serde_json::json!({ "dateAfter": after, "dateBefore": before }),
                );
                Some((after, before))
            }
            _ => bail!("Jira takes both ends of an archived date range, or neither"),
        };
        Ok(ArchivedExportPlan {
            dates,
            path: self.jira_api_path("issues/archive/export"),
            body: body.into(),
        })
    }

    /// Sends the `PUT` of `plan`, which starts the export.
    ///
    /// # Errors
    ///
    /// When the request fails or its answer names no task.
    pub(crate) async fn send_archived_export(
        &self,
        plan: &ArchivedExportPlan,
    ) -> Result<ArchivedExportSubmitted> {
        let url = self.jira_api_url("issues/archive/export");
        let write = Create::new(
            "The export may have been started",
            "your email for Jira's message (Jira runs one export at a time)",
        );
        let response = self
            .put_json(&url, &plan.body)
            .await
            .map_err(|error| write.send_failed(error))?;
        let response = Self::ensure_created(response, &write).await?;
        let raw: ExportRaw =
            Self::parse_created(response, "Failed to parse the JIRA export response", &write)
                .await?;
        let task_id = raw.task_id.filter(|id| !id.is_empty()).context(
            "Jira answered with success but named no export task; check your email before \
             asking again",
        )?;
        let mut warnings = Vec::new();
        // Atlassian's example names this filter both `archivedDate` and
        // `archivedDateRange`, and Jira ignores names it does not know.
        if let (Some((after, before)), Some(read)) = (&plan.dates, &raw.payload) {
            if !(read.contains(after.as_str()) && read.contains(before.as_str())) {
                warnings.push(
                    "Jira's echo of the filters does not show the date range, so it may not \
                     have been applied; check the dates in the file"
                        .to_string(),
                );
            }
        }
        Ok(ArchivedExportSubmitted {
            task_id,
            status: raw.status,
            filters_read: raw.payload,
            file_url: raw.file_url.filter(|url| !url.is_empty()),
            warnings,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::test_support::writes_sent;

    const WHO: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| (*k).to_string()).collect()
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// A server whose queries match `count` issues, the first of them `found`.
    async fn server_for_query(count: u64, found: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/rest/api/3/jql/parse",
            200,
            json!({"queries": [{"errors": []}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/approximate-count",
            200,
            json!({"count": count}),
        )
        .await;
        let issues: Vec<Value> = found
            .iter()
            .map(|key| json!({"id": "1", "key": key, "fields": {"summary": "S\u{1b}[2J"}}))
            .collect();
        mount(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            200,
            json!({"issues": issues}),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn blank_or_no_keys_send_nothing() {
        let server = MockServer::start().await;
        let client = client(&server);
        for action in [ArchiveAction::Archive, ArchiveAction::Unarchive] {
            for bad in [&[][..], &[""], &["  "], &["A-1", ""]] {
                let err = client
                    .plan_issue_archive(action, &keys(bad))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("nothing was sent"), "{bad:?}: {err}");
            }
        }
        let err = client.plan_jql_archive("  ", false).await.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
        client.archive_task(" ").await.unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn keys_are_trimmed_and_sent_once() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/unarchive"))
            .and(body_json(json!({"issueIdsOrKeys": ["A-1", "10002"]})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"numberOfIssuesUpdated": 2, "errors": {}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client
            .plan_issue_archive(ArchiveAction::Unarchive, &keys(&[" A-1 ", "a-1", "10002"]))
            .unwrap();
        assert_eq!(plan.path, "/rest/api/3/issue/unarchive");
        let report = client.send_issue_archive(&plan).await.unwrap();
        assert_eq!(report.problem(ArchiveAction::Unarchive, Some(2)), None);
        assert_eq!(
            report.text(ArchiveAction::Unarchive),
            "Jira unarchived 2 issues, sub-tasks included.\n"
        );
    }

    #[test]
    fn more_keys_than_one_request_takes_are_refused() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap();
        let many: Vec<String> = (0..=MAX_ARCHIVE_ISSUES).map(|n| format!("A-{n}")).collect();
        let err = client
            .plan_issue_archive(ArchiveAction::Archive, &many)
            .unwrap_err();
        assert!(err.to_string().contains("at most 1000"), "{err}");
    }

    #[tokio::test]
    async fn a_success_that_names_failures_is_a_problem() {
        let server = MockServer::start().await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issue/archive",
            200,
            json!({"numberOfIssuesUpdated": 1, "errors": {
                "issueIsSubtask": {"count": 1, "issueIdsOrKeys": ["A-2"],
                                   "message": "Issue is subtask."},
                "issuesNotFound": {"count": 0, "issueIdsOrKeys": []},
                "somethingNew": {"count": 2, "issueIdsOrKeys": ["A-3", "A-4"]},
                "oddShape": "text",
            }}),
        )
        .await;
        let client = client(&server);
        let plan = client
            .plan_issue_archive(ArchiveAction::Archive, &keys(&["A-1", "A-2", "A-3", "A-4"]))
            .unwrap();
        let report = client.send_issue_archive(&plan).await.unwrap();
        assert_eq!(
            report.text(ArchiveAction::Archive),
            "Jira archived 1 issue, sub-tasks included.\n  Not archived (1): Issue is subtask. \
             A-2\n  Not archived (0): \"text\"\n  Not archived (2): somethingNew A-3, A-4\n"
        );
        assert!(report
            .problem(ArchiveAction::Archive, Some(4))
            .unwrap()
            .starts_with("Jira did not archive every issue"));
    }

    #[test]
    fn a_shortfall_or_a_missing_count_is_a_problem() {
        let report = |updated| IssueArchiveReport {
            updated,
            failures: Vec::new(),
        };
        let short = report(Some(1)).problem(ArchiveAction::Archive, Some(3));
        assert!(short
            .unwrap()
            .starts_with("Jira archived 1 of the 3 issues"));
        // Sub-tasks make the count larger than what was named.
        assert_eq!(
            report(Some(5)).problem(ArchiveAction::Archive, Some(3)),
            None
        );
        assert!(report(None)
            .problem(ArchiveAction::Archive, Some(3))
            .is_some());
        assert_eq!(
            report(None).text(ArchiveAction::Archive),
            "Jira did not say how many issues were archived.\n"
        );
    }

    #[tokio::test]
    async fn refusals_and_unknown_outcomes_are_told_apart() {
        for (status, body, unconfirmed) in [
            (
                403,
                json!({"errorMessages": ["Only available for premium editions of Jira."]}),
                false,
            ),
            (500, json!({}), true),
            (200, json!("not a report"), true),
        ] {
            let server = MockServer::start().await;
            mount(&server, "PUT", "/rest/api/3/issue/archive", status, body).await;
            let client = client(&server);
            let plan = client
                .plan_issue_archive(ArchiveAction::Archive, &keys(&["A-1"]))
                .unwrap();
            let err = format!("{:#}", client.send_issue_archive(&plan).await.unwrap_err());
            assert_eq!(
                err.contains("may have been archived"),
                unconfirmed,
                "{status}: {err}"
            );
            assert_eq!(err.contains("premium editions"), status == 403, "{err}");
        }
    }

    #[tokio::test]
    async fn a_query_is_counted_and_sampled_before_anything_is_sent() {
        let server = server_for_query(12, &["A-1"]).await;
        let plan = client(&server)
            .plan_jql_archive(" project = A ", false)
            .await
            .unwrap();
        assert_eq!(plan.body, json!({"jql": "project = A"}));
        let reach = plan.reach();
        assert!(reach.contains("about 12 issues"), "{reach}");
        assert!(reach.contains("\n  A-1 S"), "{reach}");
        assert!(!reach.contains('\u{1b}'), "{reach}");
        assert!(reach.ends_with("... and about 11 more"), "{reach}");
        assert!(writes_sent_to_archive(&server).await.is_empty());
    }

    /// The archive requests among what `server` got: a search is a `POST` too.
    async fn writes_sent_to_archive(server: &MockServer) -> Vec<String> {
        writes_sent(server)
            .await
            .into_iter()
            .filter(|sent| sent.contains("/issue/"))
            .collect()
    }

    #[tokio::test]
    async fn a_query_that_reaches_nothing_or_too_much_is_refused() {
        for (count, found, refusal) in [
            (0, &[][..], "matches no issues"),
            (MAX_ARCHIVE_JQL_ISSUES + 1, &["A-1"][..], "at most 100000"),
        ] {
            let server = server_for_query(count, found).await;
            let err = client(&server)
                .plan_jql_archive("project = A", false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(refusal), "{err}");
        }
    }

    #[tokio::test]
    async fn a_query_jira_will_not_count_is_refused() {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/rest/api/3/jql/parse",
            200,
            json!({"queries": [{"errors": []}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            200,
            json!({"issues": []}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/approximate-count",
            400,
            json!({"errorMessages": ["Unbounded JQL queries are not allowed here."]}),
        )
        .await;
        let err = client(&server)
            .plan_jql_archive("ORDER BY created", false)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("nothing was archived"), "{err}");
        assert!(err.contains("Unbounded"), "{err}");
    }

    #[tokio::test]
    async fn an_archive_by_query_answers_only_with_its_task() {
        let server = server_for_query(1, &["A-1"]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/archive"))
            .and(body_json(json!({"jql": "project = A"})))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_json(json!("https://example.atlassian.net/rest/api/3/task/1010")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_jql_archive("project = A", false).await.unwrap();
        let task = client.send_jql_archive(&plan).await.unwrap();
        assert_eq!(task.task_id, "1010");
    }

    #[tokio::test]
    async fn an_answer_that_names_no_task_is_not_followed() {
        let server = server_for_query(1, &["A-1"]).await;
        mount(&server, "POST", "/rest/api/3/issue/archive", 202, json!({})).await;
        let client = client(&server);
        let plan = client.plan_jql_archive("project = A", false).await.unwrap();
        let err = client.send_jql_archive(&plan).await.unwrap_err();
        assert!(err.to_string().contains("names no task"), "{err}");
    }

    #[tokio::test]
    async fn an_archive_already_running_is_reported_as_jira_says() {
        let server = server_for_query(1, &["A-1"]).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/issue/archive",
            412,
            json!({"errorMessages": ["An issue archival task is already running with ID 1010."]}),
        )
        .await;
        let client = client(&server);
        let plan = client.plan_jql_archive("project = A", false).await.unwrap();
        let err = format!("{:#}", client.send_jql_archive(&plan).await.unwrap_err());
        assert!(err.contains("already running with ID 1010"), "{err}");
    }

    /// The task `GET` answers with `body`, read.
    async fn task_of(body: Value) -> ArchiveTask {
        let server = MockServer::start().await;
        mount(&server, "GET", "/rest/api/3/task/1010", 200, body).await;
        client(&server).archive_task("1010").await.unwrap()
    }

    #[tokio::test]
    async fn a_task_reports_what_its_result_says() {
        let partly = json!({"numberOfIssuesUpdated": 3, "errors": {
            "issuesNotFound": {"count": 1, "issueIdsOrKeys": ["A-9"]}
        }});
        // The result as an object, and as its text.
        for result in [partly.clone(), Value::String(partly.to_string())] {
            let task = task_of(json!({
                "id": "1010", "status": "COMPLETE", "progress": 100, "result": result,
            }))
            .await;
            assert!(task
                .problem()
                .unwrap()
                .contains("did not archive every issue"));
            let text = task.text();
            assert!(text.contains("Jira archived 3 issues"), "{text}");
            assert!(text.contains("issuesNotFound A-9"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_task_that_reports_no_count_is_not_called_a_success() {
        let task = task_of(json!({"status": "COMPLETE", "message": "Done", "result": "ok"})).await;
        assert_eq!(task.problem(), None);
        assert_eq!(task.task_id, "1010");
        let text = task.text();
        assert!(text.contains("  Done\n  Result: \"ok\"\n"), "{text}");
        assert!(text.contains("no count of issues"), "{text}");
        let bare = task_of(json!({"status": "COMPLETE", "result": null})).await;
        assert!(bare.text().contains("no count of issues"));
    }

    #[tokio::test]
    async fn a_task_that_archived_nothing_is_a_problem() {
        let none = json!({"count": 0, "issueIdsOrKeys": []});
        for result in [
            json!({"numberOfIssuesUpdated": 0}),
            json!({"numberOfIssuesUpdated": 0, "errors": {"issuesNotFound": none}}),
            json!({"errors": {"issuesNotFound": none, "issueIsSubtask": none}}),
        ] {
            let task = task_of(json!({"status": "COMPLETE", "result": result.clone()})).await;
            let problem = task.problem().unwrap_or_else(|| panic!("{result}"));
            assert!(problem.contains("any issue was archived"), "{problem}");
            assert_eq!(task.note, None, "{result}");
        }
        // Jira lists every reason with a count of 0 when nothing went wrong.
        let task = task_of(json!({"status": "COMPLETE", "result": {
            "numberOfIssuesUpdated": 2, "errors": {"issuesNotFound": none}
        }}))
        .await;
        assert_eq!(task.problem(), None);
    }

    #[tokio::test]
    async fn a_task_that_failed_is_a_problem_and_a_running_one_is_not() {
        let failed = task_of(json!({"status": "FAILED"})).await;
        assert!(failed
            .problem()
            .unwrap()
            .contains("ended with status FAILED"));
        let running = task_of(json!({"status": "RUNNING", "progress": 4})).await;
        assert!(!running.is_finished());
        assert_eq!(running.problem(), None);
        assert_eq!(running.text(), "Task 1010: RUNNING, 4%.\n");
    }

    #[tokio::test]
    async fn waiting_ends_at_the_timeout_and_says_how_to_check() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/1010",
            200,
            json!({"status": "RUNNING"}),
        )
        .await;
        let err = client(&server)
            .wait_for_archive_task("1010", Duration::from_millis(1), Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("jira archive-status 1010"),
            "{err}"
        );
    }

    fn filters() -> ArchivedIssueFilters {
        ArchivedIssueFilters {
            projects: Some(keys(&["A"])),
            archived_by: Some(keys(&[WHO])),
            reporters: Some(keys(&[WHO])),
            issue_types: Some(keys(&["10001"])),
            archived_after: Some("2023-01-01".to_string()),
            archived_before: Some("2023-01-12".to_string()),
        }
    }

    #[tokio::test]
    async fn export_sends_the_specs_filter_names() {
        let server = MockServer::start().await;
        let body = json!({
            "projects": ["A"], "archivedBy": [WHO], "reporters": [WHO],
            "issueTypes": ["10001"],
            "archivedDateRange": {"dateAfter": "2023-01-01", "dateBefore": "2023-01-12"},
        });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issues/archive/export"))
            .and(body_json(&body))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "taskId": "10990", "status": "ENQUEUED", "progress": 0,
                "submittedTime": 1_623_230_887_000_u64,
                "payload": "{archivedDate={dateAfterInstant=2023-01-01, \
                            dateBeforeInstant=2023-01-12}}",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_archived_export(&filters()).unwrap();
        assert_eq!(plan.body, body);
        assert!(plan
            .summary()
            .starts_with("export the archived issues matching"));
        let submitted = client.send_archived_export(&plan).await.unwrap();
        assert_eq!(submitted.task_id, "10990");
        assert!(submitted.warnings.is_empty(), "{:?}", submitted.warnings);
    }

    #[tokio::test]
    async fn export_warns_when_jira_does_not_echo_the_dates() {
        let server = MockServer::start().await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issues/archive/export",
            202,
            json!({"taskId": "1", "payload": "{projects=[A]}"}),
        )
        .await;
        let client = client(&server);
        let plan = client.plan_archived_export(&filters()).unwrap();
        let submitted = client.send_archived_export(&plan).await.unwrap();
        assert!(submitted.warnings[0].contains("date range"));
    }

    #[tokio::test]
    async fn export_without_a_task_is_not_claimed() {
        let server = MockServer::start().await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issues/archive/export",
            202,
            json!({}),
        )
        .await;
        let client = client(&server);
        let plan = client
            .plan_archived_export(&ArchivedIssueFilters::default())
            .unwrap();
        assert!(plan.summary().starts_with("export every archived issue"));
        let err = client.send_archived_export(&plan).await.unwrap_err();
        assert!(err.to_string().contains("named no export task"), "{err}");
    }

    #[tokio::test]
    async fn export_refuses_empty_blank_and_wrong_filters() {
        let server = MockServer::start().await;
        let client = client(&server);
        let none = ArchivedIssueFilters::default;
        let with = |change: fn(&mut ArchivedIssueFilters)| {
            let mut filters = none();
            change(&mut filters);
            filters
        };
        for (filters, refusal) in [
            (with(|f| f.projects = Some(Vec::new())), "empty"),
            (with(|f| f.projects = Some(vec![" ".into()])), "blank"),
            (with(|f| f.archived_by = Some(vec![String::new()])), "blank"),
            (
                with(|f| f.reporters = Some(vec!["Alice".into()])),
                "not an account ID",
            ),
            (
                with(|f| f.issue_types = Some(vec!["Bug".into()])),
                "not an ID",
            ),
            (
                with(|f| f.archived_after = Some("2023-01-01".into())),
                "both ends",
            ),
            (
                with(|f| {
                    f.archived_after = Some(String::new());
                    f.archived_before = Some("2023-01-01".into());
                }),
                "not a date",
            ),
            (
                with(|f| {
                    f.archived_after = Some("2023-02-01".into());
                    f.archived_before = Some("2023-01-01".into());
                }),
                "later than",
            ),
        ] {
            let err = client.plan_archived_export(&filters).unwrap_err();
            assert!(err.to_string().contains(refusal), "{refusal}: {err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn a_personal_access_token_is_refused() {
        let client = AtlassianClient::with_auth(
            "https://jira.example.com",
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = client
            .plan_issue_archive(ArchiveAction::Archive, &keys(&["A-1"]))
            .unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");
        client
            .plan_archived_export(&ArchivedIssueFilters::default())
            .unwrap_err();
    }
}
