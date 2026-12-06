//! Cross-product standup / user activity report (rust-works/jiraiya#454).
//!
//! Collects a user's recent Jira issue changes (enriched with field-level
//! changelogs via `POST /rest/api/3/changelog/bulkfetch`, building on #443),
//! Jira worklogs (`worklogAuthor` JQL + `GET /rest/api/3/issue/{key}/worklog`),
//! and Confluence edits (`GET /wiki/rest/api/search` with `contributor = ...`)
//! across a time window in one call.
//!
//! Server and Data Center (PAT authentication) are refused before any request
//! is sent, since bulk changelogs, Jira worklogs, and Confluence search rely
//! on Atlassian Cloud endpoints.

use std::cmp::Ordering;
use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use futures::stream::{self, StreamExt};
use jiff::civil::{Date, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::atlassian::account_id::{is_account_id, not_an_account_id};
use crate::atlassian::blog_date;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_deployment::ConfluenceServerDcGap;
use crate::atlassian::confluence_types::{ConfluenceSearchResult, SearchExcerpt};
use crate::atlassian::jira_bulk_read::BulkOutcome;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{JiraChangelogEntry, JiraChangelogItem, JiraIssue};
use crate::atlassian::query_literal::{cql_literal, jql_literal};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::search::{parse_timestamp, SearchSource};
use crate::atlassian::warnings;

/// Default lookback window when `--since` / `since` is omitted (last 24 hours).
pub const DEFAULT_SINCE: &str = "1d";

/// Default per-section cap on the CLI.
pub const DEFAULT_CLI_LIMIT: u32 = 25;

/// Default per-section cap on the MCP server.
pub const DEFAULT_MCP_LIMIT: u32 = 20;

/// Extra candidates fetched beyond `limit` before client-side timestamp
/// filtering so timezone-padded edge items do not starve a bounded listing.
const SPARE_CANDIDATES: u32 = 25;

/// Bounded concurrency when reading per-issue worklogs on the current task.
const CONCURRENT_WORKLOG_READS: usize = 4;

/// Millisecond cushion applied to `startedAfter` / `startedBefore` query
/// parameters so exact-second boundary worklogs are never excluded by strict
/// server-side inequalities; client-side filtering enforces exact `[since,
/// until]`.
const WORKLOG_BOUND_PAD_MS: i64 = 1_000;

/// Resolved inclusive `[since, until]` time window for an activity report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityWindow {
    /// Start of the window (inclusive).
    pub since: Timestamp,
    /// End of the window (inclusive).
    pub until: Timestamp,
    /// Whether the caller supplied an explicit upper bound (`until`).
    pub until_explicit: bool,
}

/// Parameters for [`fetch_activity`].
#[derive(Debug, Clone, Copy)]
pub struct ActivityOptions<'a> {
    /// Lower time bound (`30m`, `2h`, `1d`, `2026-12-01`, RFC 3339). Default:
    /// [`DEFAULT_SINCE`].
    pub since: Option<&'a str>,
    /// Upper time bound (same forms; date-only `YYYY-MM-DD` is inclusive
    /// through `23:59:59.999Z`). Default: now.
    pub until: Option<&'a str>,
    /// Products to query. Empty means both Jira and Confluence.
    pub sources: &'a [SearchSource],
    /// Target Atlassian Cloud account ID. `None` means the authenticated user.
    pub account_id: Option<&'a str>,
    /// Optional Jira project key filter.
    pub project: Option<&'a str>,
    /// Optional Confluence space key filter.
    pub space: Option<&'a str>,
    /// Maximum items returned per section (`0` = unlimited).
    pub limit: u32,
}

impl ActivityOptions<'_> {
    /// Validates all options (time bounds, source/filter pairing, account ID
    /// shape) before loading credentials or making any HTTP request.
    pub fn validate(&self) -> Result<()> {
        validate_options(self, blog_date::now()).map(|_| ())
    }
}

/// Target user metadata included in an [`ActivityReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityUser {
    /// Atlassian Cloud account ID, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Display name (from `GET /rest/api/3/myself`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// One user-authored changelog entry on a Jira issue inside the window.
#[derive(Debug, Clone, Serialize)]
pub struct JiraActivityChange {
    /// Changelog entry ID.
    pub id: String,
    /// RFC 3339 timestamp of the change.
    pub created: String,
    /// Individual field changes in this entry.
    pub items: Vec<JiraChangelogItem>,
}

/// A Jira issue the user created, updated, or commented on inside the window.
#[derive(Debug, Clone, Serialize)]
pub struct JiraIssueActivity {
    /// Issue key (e.g., `PROJ-123`).
    pub key: String,
    /// Issue summary.
    pub summary: String,
    /// Issue type name (e.g., `Bug`, `Task`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Current status name (e.g., `In Progress`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Project key (e.g., `PROJ`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Absolute web UI link to the issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Whether the user created this issue inside the activity window.
    pub created_by_user: bool,
    /// Timestamp of the user's most recent activity on this issue in the
    /// window (or the issue's `updated` timestamp for non-changelog updates
    /// such as comments).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<String>,
    /// User-authored changelog entries inside the window, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<JiraActivityChange>,
}

/// A single worklog entry logged by the user inside the window.
#[derive(Debug, Clone, Serialize)]
pub struct WorklogActivity {
    /// Parent issue key (e.g., `PROJ-123`).
    pub issue_key: String,
    /// Parent issue summary.
    pub issue_summary: String,
    /// Parent issue project key, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Absolute web UI link to the parent issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    /// Worklog ID.
    pub id: String,
    /// ISO 8601 timestamp when the logged work started.
    pub started: String,
    /// Human-readable time spent (e.g., `"1h 30m"`).
    pub time_spent: String,
    /// Time spent in seconds.
    pub time_spent_seconds: u64,
    /// Worklog comment as JFM markdown, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Explanation when a worklog comment could not be rendered as JFM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_unrendered: Option<String>,
}

/// A Confluence page, blog post, comment, or other content item modified in
/// the window that the user contributed to.
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceActivity {
    /// Content ID.
    pub id: String,
    /// Content type (`page`, `blogpost`, `comment`, …).
    #[serde(rename = "type")]
    pub content_type: String,
    /// Content title.
    pub title: String,
    /// Space key, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Absolute web UI link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Last-modified timestamp (ISO 8601), when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// Parent content ID (e.g. page holding a comment), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Parent content title, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_title: Option<String>,
}

/// Summary of the Jira side of an [`ActivityReport`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraActivitySourceSummary {
    /// Number of Jira issues returned in `jira_issues`.
    pub issues_returned: u32,
    /// Whether more Jira issues matched than were returned.
    pub issues_has_more: bool,
    /// Number of worklog entries returned in `worklogs`.
    pub worklogs_returned: u32,
    /// Whether more worklog entries matched than were returned.
    pub worklogs_has_more: bool,
    /// Error message when Jira failed while Confluence succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Summary of the Confluence side of an [`ActivityReport`].
#[derive(Debug, Clone, Serialize)]
pub struct ConfluenceActivitySourceSummary {
    /// Number of Confluence items returned in `confluence_content`.
    pub returned: u32,
    /// Whether more Confluence items matched than were returned.
    pub has_more: bool,
    /// Error message when Confluence failed while Jira succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Per-source outcome summaries for [`ActivityReport`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct ActivitySources {
    /// Jira summary, present when Jira was queried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira: Option<JiraActivitySourceSummary>,
    /// Confluence summary, present when Confluence was queried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confluence: Option<ConfluenceActivitySourceSummary>,
}

/// Cross-product standup / user activity report.
#[derive(Debug, Clone, Serialize)]
pub struct ActivityReport {
    /// Lower bound of the activity window (RFC 3339 UTC, inclusive).
    #[serde(with = "crate::utils::time::serde_rfc3339")]
    pub since: Timestamp,
    /// Upper bound of the activity window (RFC 3339 UTC, inclusive).
    #[serde(with = "crate::utils::time::serde_rfc3339")]
    pub until: Timestamp,
    /// Target user identity, when resolved or explicitly provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<ActivityUser>,
    /// Jira issues changed or created by the user in the window, newest first.
    pub jira_issues: Vec<JiraIssueActivity>,
    /// Jira worklogs logged by the user in the window, newest first.
    pub worklogs: Vec<WorklogActivity>,
    /// Total time logged across the returned `worklogs`, in seconds.
    pub total_time_spent_seconds: u64,
    /// Human-readable formatting of `total_time_spent_seconds`.
    pub total_time_spent: String,
    /// Confluence content edited by the user in the window, newest first.
    pub confluence_content: Vec<ConfluenceActivity>,
    /// Per-source counts, truncation flags, and any partial failure errors.
    pub sources: ActivitySources,
}

impl ActivityReport {
    /// Whether any section was truncated by `limit`.
    #[must_use]
    pub fn any_has_more(&self) -> bool {
        self.sources
            .jira
            .as_ref()
            .is_some_and(|j| j.issues_has_more || j.worklogs_has_more)
            || self.sources.confluence.as_ref().is_some_and(|c| c.has_more)
    }

    /// Whether the report contains no Jira issues, no worklogs, and no
    /// Confluence content.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.jira_issues.is_empty()
            && self.worklogs.is_empty()
            && self.confluence_content.is_empty()
    }
}

/// Formats a duration in seconds as human-readable hours, minutes, and seconds
/// (e.g. `"0m"`, `"45s"`, `"1h 30m"`).
///
/// Uses hours rather than days to avoid ambiguity between 8-hour workdays and
/// 24-hour calendar days.
#[must_use]
pub fn format_duration_seconds(seconds: u64) -> String {
    if seconds == 0 {
        return "0m".to_string();
    }
    let hours = seconds / 3600;
    let mins = (seconds % 3600) / 60;
    let secs = seconds % 60;
    let mut parts = Vec::with_capacity(3);
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

/// Parses a `--since` or `--until` bound relative to `now`:
///
/// 1. Full ISO 8601 / RFC 3339 timestamp with `Z` or numeric offset.
/// 2. Date-only `YYYY-MM-DD`: midnight UTC (`00:00:00Z`) when `end_of_day` is
///    false, or end-of-day UTC (`23:59:59.999Z`) when `end_of_day` is true.
/// 3. Relative duration back from `now`: `<n><unit>` where `<unit>` is
///    `s`, `m`, `h`, `d`, or `w` (e.g., `30m`, `2h`, `1d`, `2w`).
pub fn parse_time_bound_at(input: &str, now: Timestamp, end_of_day: bool) -> Result<Timestamp> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Time bound must not be empty");
    }

    if let Some(ts) = parse_timestamp(trimmed) {
        return Ok(ts);
    }

    if let Some(date) = parse_strict_date(trimmed) {
        let time = if end_of_day {
            Time::new(23, 59, 59, 999_000_000).context("Failed to construct end-of-day time")?
        } else {
            Time::midnight()
        };
        return Offset::UTC
            .to_timestamp(date.to_datetime(time))
            .with_context(|| format!("Invalid date {trimmed:?}"));
    }

    parse_relative_duration_at(trimmed, now)
}

/// Parses a strict `YYYY-MM-DD` date string.
fn parse_strict_date(s: &str) -> Option<Date> {
    let shaped = s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    shaped.then(|| s.parse::<Date>().ok()).flatten()
}

/// Parses a relative duration (`30m`, `2h`, `1d`, `2w`, `45s`) into
/// `now - duration`.
fn parse_relative_duration_at(s: &str, now: Timestamp) -> Result<Timestamp> {
    let split = s.find(|c: char| !c.is_ascii_digit()).with_context(|| {
        format!(
            "Invalid time bound {s:?}: expected a duration (e.g. 30m, 2h, 1d, 2w), date \
             (YYYY-MM-DD), or RFC 3339 timestamp"
        )
    })?;
    let (num, unit) = s.split_at(split);
    let count: i64 = num.parse().with_context(|| {
        format!(
            "Invalid time bound {s:?}: expected a duration (e.g. 30m, 2h, 1d, 2w), date \
             (YYYY-MM-DD), or RFC 3339 timestamp"
        )
    })?;
    let unit_secs: i64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        other => bail!("Invalid duration unit {other:?} in {s:?} (use s, m, h, d, or w)"),
    };
    count
        .checked_mul(unit_secs)
        .and_then(|secs| now.checked_sub(SignedDuration::from_secs(secs)).ok())
        .with_context(|| format!("Time bound {s:?} is out of range"))
}

/// Resolves `since` and `until` bounds against `now`, rejecting inverted
/// windows (`since > until`).
pub fn parse_activity_window_at(
    since: Option<&str>,
    until: Option<&str>,
    now: Timestamp,
) -> Result<ActivityWindow> {
    let since_raw = since
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SINCE);
    let since_ts = parse_time_bound_at(since_raw, now, false)
        .with_context(|| format!("Invalid --since value {since_raw:?}"))?;

    let (until_ts, until_explicit) = match until.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => (
            parse_time_bound_at(raw, now, true)
                .with_context(|| format!("Invalid --until value {raw:?}"))?,
            true,
        ),
        None => (now, false),
    };

    if since_ts > until_ts {
        bail!(
            "Invalid time window: since ({}) is after until ({})",
            crate::utils::time::rfc3339(since_ts),
            crate::utils::time::rfc3339(until_ts),
        );
    }

    Ok(ActivityWindow {
        since: since_ts,
        until: until_ts,
        until_explicit,
    })
}

/// Checked, normalised activity options ready to send requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedActivityOptions<'a> {
    window: ActivityWindow,
    run_jira: bool,
    run_confluence: bool,
    account_id: Option<&'a str>,
    project: Option<&'a str>,
    space: Option<&'a str>,
    limit: u32,
}

/// Validates and normalises activity options before loading credentials or
/// making HTTP requests.
fn validate_options<'a>(
    options: &'a ActivityOptions<'a>,
    now: Timestamp,
) -> Result<ValidatedActivityOptions<'a>> {
    let window = parse_activity_window_at(options.since, options.until, now)?;
    let present = |value: Option<&'a str>| value.map(str::trim).filter(|v| !v.is_empty());
    let project = present(options.project);
    let space = present(options.space);
    let account_id = present(options.account_id);

    if let Some(id) = account_id {
        if !is_account_id(id) {
            return Err(not_an_account_id("The account ID", id));
        }
    }

    let (run_jira, run_confluence) = if options.sources.is_empty() {
        (true, true)
    } else {
        (
            options.sources.contains(&SearchSource::Jira),
            options.sources.contains(&SearchSource::Confluence),
        )
    };

    if project.is_some() && !run_jira {
        bail!("The project filter cannot be used when Jira is excluded from sources");
    }
    if space.is_some() && !run_confluence {
        bail!("The space filter cannot be used when Confluence is excluded from sources");
    }

    Ok(ValidatedActivityOptions {
        window,
        run_jira,
        run_confluence,
        account_id,
        project,
        space,
        limit: options.limit,
    })
}

/// Computes `YYYY-MM-DD` date strings padded by 1 day on each end to account
/// for site/user timezone offsets and JQL `updatedBy` day-rounding.
pub(crate) fn padded_date_range(window: ActivityWindow) -> (String, Option<String>) {
    let since_date = Offset::UTC.to_datetime(window.since).date();
    let from_date = since_date.yesterday().unwrap_or(since_date);
    let to_date = window.until_explicit.then(|| {
        let until_date = Offset::UTC.to_datetime(window.until).date();
        let padded = until_date.tomorrow().unwrap_or(until_date);
        padded.strftime("%Y-%m-%d").to_string()
    });
    (from_date.strftime("%Y-%m-%d").to_string(), to_date)
}

/// Builds the Jira JQL query finding issues updated by `account_id` in the
/// padded date window.
pub(crate) fn build_updated_by_jql(
    account_id: &str,
    from_date: &str,
    to_date: Option<&str>,
    project: Option<&str>,
) -> String {
    let mut clauses = Vec::new();
    if let Some(project) = project {
        clauses.push(format!("project = {}", jql_literal(project)));
    }
    let updated_by = match to_date {
        Some(to) => format!(
            "issuekey IN updatedBy({}, {}, {})",
            jql_literal(account_id),
            jql_literal(from_date),
            jql_literal(to),
        ),
        None => format!(
            "issuekey IN updatedBy({}, {})",
            jql_literal(account_id),
            jql_literal(from_date),
        ),
    };
    clauses.push(updated_by);
    format!("{} ORDER BY updated DESC", clauses.join(" AND "))
}

/// Builds the Jira JQL query finding issues where `account_id` logged work in
/// the padded date window.
pub(crate) fn build_worklog_jql(
    account_id: &str,
    from_date: &str,
    to_date: Option<&str>,
    project: Option<&str>,
) -> String {
    let mut clauses = Vec::new();
    if let Some(project) = project {
        clauses.push(format!("project = {}", jql_literal(project)));
    }
    clauses.push(format!("worklogAuthor = {}", jql_literal(account_id)));
    clauses.push(format!("worklogDate >= {}", jql_literal(from_date)));
    if let Some(to) = to_date {
        clauses.push(format!("worklogDate <= {}", jql_literal(to)));
    }
    format!("{} ORDER BY updated DESC", clauses.join(" AND "))
}

/// Builds the Confluence CQL query finding content contributed to by
/// `account_id` (or `currentUser()` when `None`) and modified in the padded
/// date window.
pub(crate) fn build_confluence_activity_cql(
    account_id: Option<&str>,
    from_date: &str,
    to_date: Option<&str>,
    space: Option<&str>,
) -> String {
    let mut clauses = Vec::new();
    if let Some(space) = space {
        clauses.push(format!("space = {}", cql_literal(space)));
    }
    match account_id {
        Some(id) => clauses.push(format!("contributor = {}", cql_literal(id))),
        None => clauses.push("contributor = currentUser()".to_string()),
    }
    clauses.push(format!("lastmodified >= {}", cql_literal(from_date)));
    if let Some(to) = to_date {
        clauses.push(format!("lastmodified <= {}", cql_literal(to)));
    }
    format!("{} ORDER BY lastmodified DESC", clauses.join(" AND "))
}

/// Fetches a cross-product standup / activity report for the configured user
/// and time window.
///
/// Refuses Server/Data Center (PAT auth) before sending any HTTP request.
/// When both Jira and Confluence are requested, both branches run concurrently
/// on the current task via `tokio::join!`; if one product fails, the other's
/// activity is returned alongside a warning and `sources.<failed>.error`.
pub async fn fetch_activity(
    client: &AtlassianClient,
    options: &ActivityOptions<'_>,
) -> Result<ActivityReport> {
    let opts = validate_options(options, blog_date::now())?;

    if opts.run_jira {
        client.require_jira_cloud("Generating an activity report", ServerDcGap::CloudOnly)?;
    }
    if opts.run_confluence {
        client.require_confluence_cloud(
            "Generating an activity report",
            ConfluenceServerDcGap::ResponseShape,
        )?;
    }

    let (jira_outcome, confluence_outcome) = match (opts.run_jira, opts.run_confluence) {
        (true, true) => {
            let (j, c) = tokio::join!(
                Box::pin(fetch_jira_activity(client, opts)),
                Box::pin(fetch_confluence_activity(client, opts)),
            );
            (Some(j), Some(c))
        }
        (true, false) => (
            Some(Box::pin(fetch_jira_activity(client, opts)).await),
            None,
        ),
        (false, true) => (
            None,
            Some(Box::pin(fetch_confluence_activity(client, opts)).await),
        ),
        (false, false) => unreachable!("validate_options always enables at least one source"), // patchcov: coverage ignore-line reason="validate_options always enables at least one source"
    };

    assemble_report(opts, jira_outcome, confluence_outcome)
}

/// Raw outcome from the Jira side of the activity report.
struct JiraActivityOutcome {
    user: ActivityUser,
    issues: Vec<JiraIssueActivity>,
    issues_has_more: bool,
    worklogs: Vec<WorklogActivity>,
    worklogs_has_more: bool,
}

/// Raw outcome from the Confluence side of the activity report.
struct ConfluenceActivityOutcome {
    items: Vec<ConfluenceActivity>,
    has_more: bool,
}

/// Fetches Jira issue changes (with bulk changelogs) and Jira worklogs for
/// the target user in `opts.window`.
async fn fetch_jira_activity(
    client: &AtlassianClient,
    opts: ValidatedActivityOptions<'_>,
) -> Result<JiraActivityOutcome> {
    let (account_id, display_name) = if let Some(id) = opts.account_id {
        (id.to_string(), None)
    } else {
        let me = client
            .get_myself()
            .await
            .context("Failed to resolve current Jira user via /rest/api/3/myself")?;
        if me.account_id.trim().is_empty() {
            bail!("Jira /rest/api/3/myself response did not include an accountId");
        }
        let name = (!me.display_name.trim().is_empty()).then_some(me.display_name);
        (me.account_id, name)
    };

    let (from_date, to_date) = padded_date_range(opts.window);
    let candidate_limit = if opts.limit == 0 {
        0
    } else {
        opts.limit.saturating_add(SPARE_CANDIDATES)
    };

    let updated_jql =
        build_updated_by_jql(&account_id, &from_date, to_date.as_deref(), opts.project);
    let worklog_jql = build_worklog_jql(&account_id, &from_date, to_date.as_deref(), opts.project);
    let issue_fields = vec![
        "updated".to_string(),
        "created".to_string(),
        "creator".to_string(),
        "project".to_string(),
    ];
    let worklog_issue_fields = vec!["project".to_string()];

    let (updated_res, worklog_res) = tokio::join!(
        client.search_issues(&updated_jql, candidate_limit, &issue_fields),
        client.search_issues(&worklog_jql, candidate_limit, &worklog_issue_fields),
    );

    let (updated_search, worklog_search) = match (updated_res, worklog_res) {
        (Err(u), Err(w)) => {
            bail!("Jira activity queries failed:\n  issues: {u:#}\n  worklogs: {w:#}")
        }
        (Err(u), Ok(w)) => {
            warnings::report(format!(
                "Jira updated-issues query failed ({u:#}); showing worklogs only"
            ));
            (None, Some(w))
        }
        (Ok(u), Err(w)) => {
            warnings::report(format!(
                "Jira worklog query failed ({w:#}); omitting worklogs"
            ));
            (Some(u), None)
        }
        (Ok(u), Ok(w)) => (Some(u), Some(w)),
    };

    let ((issues, issues_has_more), (worklogs, worklogs_has_more)) = tokio::join!(
        enrich_jira_issues(client, updated_search, &account_id, opts.window, opts.limit),
        collect_jira_worklogs(client, worklog_search, &account_id, opts.window, opts.limit),
    );

    Ok(JiraActivityOutcome {
        user: ActivityUser {
            account_id: Some(account_id),
            display_name,
        },
        issues,
        issues_has_more,
        worklogs,
        worklogs_has_more,
    })
}

/// Batch-fetches changelogs (via #443's `bulk_fetch_changelogs`) for candidate
/// Jira issues, filters each issue's changelog entries strictly to `account_id`
/// and `window`, and returns issues ordered newest activity first.
async fn enrich_jira_issues(
    client: &AtlassianClient,
    search: Option<crate::atlassian::jira_types::JiraSearchResult>,
    account_id: &str,
    window: ActivityWindow,
    limit: u32,
) -> (Vec<JiraIssueActivity>, bool) {
    let Some(search) = search else {
        return (Vec::new(), false);
    };
    if search.issues.is_empty() {
        return (Vec::new(), false);
    }

    let keys: Vec<String> = search.issues.iter().map(|i| i.key.clone()).collect();
    let mut changelog_map: HashMap<String, Vec<JiraChangelogEntry>> = HashMap::new();
    match client.bulk_fetch_changelogs(&keys, 0).await {
        Ok(entries) => {
            for entry in entries {
                match entry.outcome {
                    BulkOutcome::Read(list) => {
                        changelog_map.insert(entry.key, list);
                    }
                    BulkOutcome::Failed(reason) => {
                        warnings::report(format!(
                            "Could not read changelog for {}: {reason}",
                            entry.key
                        ));
                    }
                }
            }
        }
        Err(err) => {
            warnings::report(format!(
                "Could not fetch bulk Jira changelogs ({err:#}); showing issue summaries without \
                 field change details"
            ));
        }
    }

    let instance_url = client.instance_url();
    let mut enriched: Vec<(Option<Timestamp>, JiraIssueActivity)> = Vec::new();

    for issue in &search.issues {
        let raw_changes = changelog_map.remove(&issue.key).unwrap_or_default();
        let mut user_changes: Vec<(Timestamp, JiraActivityChange)> = raw_changes
            .into_iter()
            .filter_map(|entry| {
                if entry.author_account_id.as_deref() != Some(account_id) {
                    return None;
                }
                let ts = parse_timestamp(&entry.created)?;
                if ts < window.since || ts > window.until {
                    return None;
                }
                Some((
                    ts,
                    JiraActivityChange {
                        id: entry.id,
                        created: entry.created,
                        items: entry.items,
                    },
                ))
            })
            .collect();
        // Keep chronological (oldest-first) order within an issue so status
        // transitions read naturally.
        user_changes.sort_by_key(|(ts, _)| *ts);

        let created_str = custom_field_str(issue, "created");
        let created_ts = created_str.as_deref().and_then(parse_timestamp);
        let creator_id = custom_field_nested_str(issue, "creator", "accountId");
        let created_by_user = creator_id.as_deref() == Some(account_id)
            && created_ts.is_some_and(|ts| ts >= window.since && ts <= window.until);

        let updated_str = custom_field_str(issue, "updated");
        let updated_ts = updated_str.as_deref().and_then(parse_timestamp);
        let updated_in_window =
            updated_ts.is_some_and(|ts| ts >= window.since && ts <= window.until);

        if user_changes.is_empty() && !created_by_user && !updated_in_window {
            // Outside the exact window (matched only because of ±1-day
            // timezone padding or updatedBy day-rounding).
            continue;
        }

        // Latest timestamp of the user's activity on this issue.
        let (sort_ts, activity_at) = match (user_changes.last(), created_by_user) {
            (Some((c_ts, change)), _) => (Some(*c_ts), Some(change.created.clone())),
            (None, true) => (created_ts, created_str),
            (None, false) => (updated_ts, updated_str),
        };

        let changes = user_changes.into_iter().map(|(_, c)| c).collect();
        enriched.push((
            sort_ts,
            JiraIssueActivity {
                key: issue.key.clone(),
                summary: issue.summary.clone(),
                issue_type: issue.issue_type.clone(),
                status: issue.status.clone(),
                project: issue_project_key(issue),
                url: issue_browse_url(instance_url, &issue.key),
                created_by_user,
                activity_at,
                changes,
            },
        ));
    }

    sort_newest_first(&mut enriched);
    let mut items: Vec<JiraIssueActivity> = enriched.into_iter().map(|(_, item)| item).collect();
    let truncated = limit > 0 && items.len() > limit as usize;
    if limit > 0 {
        items.truncate(limit as usize);
    }
    (items, search.has_more || truncated)
}

/// Fetches worklogs for candidate issues concurrently on the current task,
/// filters strictly to `account_id` and `window`, and returns them newest
/// first.
async fn collect_jira_worklogs(
    client: &AtlassianClient,
    search: Option<crate::atlassian::jira_types::JiraSearchResult>,
    account_id: &str,
    window: ActivityWindow,
    limit: u32,
) -> (Vec<WorklogActivity>, bool) {
    let Some(search) = search else {
        return (Vec::new(), false);
    };
    if search.issues.is_empty() {
        return (Vec::new(), false);
    }

    let started_after_ms = Some(
        window
            .since
            .as_millisecond()
            .saturating_sub(WORKLOG_BOUND_PAD_MS),
    );
    let started_before_ms = Some(
        window
            .until
            .as_millisecond()
            .saturating_add(WORKLOG_BOUND_PAD_MS),
    );
    let instance_url = client.instance_url();

    let fetched: Vec<(
        JiraIssue,
        Result<Vec<crate::atlassian::jira_types::JiraWorklog>>,
    )> = stream::iter(search.issues)
        .map(|issue| async move {
            let res = client
                .get_worklogs_in_window(&issue.key, started_after_ms, started_before_ms)
                .await;
            (issue, res)
        })
        .buffer_unordered(CONCURRENT_WORKLOG_READS)
        .collect()
        .await;

    let mut entries: Vec<(Timestamp, WorklogActivity)> = Vec::new();
    for (issue, res) in fetched {
        let worklogs = match res {
            Ok(list) => list,
            Err(err) => {
                warnings::report(format!(
                    "Could not read worklogs for {}: {err:#}",
                    issue.key
                ));
                continue;
            }
        };
        let project = issue_project_key(&issue);
        let issue_url = issue_browse_url(instance_url, &issue.key);
        for w in worklogs {
            if w.author_account_id.as_deref() != Some(account_id) {
                continue;
            }
            let Some(ts) = parse_timestamp(&w.started) else {
                continue;
            };
            if ts < window.since || ts > window.until {
                continue;
            }
            entries.push((
                ts,
                WorklogActivity {
                    issue_key: issue.key.clone(),
                    issue_summary: issue.summary.clone(),
                    project: project.clone(),
                    issue_url: issue_url.clone(),
                    id: w.id,
                    started: w.started,
                    time_spent: w.time_spent,
                    time_spent_seconds: w.time_spent_seconds,
                    comment: w.comment,
                    comment_unrendered: w.comment_unrendered,
                },
            ));
        }
    }

    entries.sort_by(|(a, _), (b, _)| b.cmp(a));
    let mut items: Vec<WorklogActivity> = entries.into_iter().map(|(_, item)| item).collect();
    let truncated = limit > 0 && items.len() > limit as usize;
    if limit > 0 {
        items.truncate(limit as usize);
    }
    (items, search.has_more || truncated)
}

/// Fetches Confluence content contributed to by the user and modified inside
/// `opts.window`, ordered newest first.
async fn fetch_confluence_activity(
    client: &AtlassianClient,
    opts: ValidatedActivityOptions<'_>,
) -> Result<ConfluenceActivityOutcome> {
    let (from_date, to_date) = padded_date_range(opts.window);
    let cql =
        build_confluence_activity_cql(opts.account_id, &from_date, to_date.as_deref(), opts.space);
    let candidate_limit = if opts.limit == 0 {
        0
    } else {
        opts.limit.saturating_add(SPARE_CANDIDATES)
    };
    let search = client
        .search_confluence(&cql, candidate_limit, SearchExcerpt::None)
        .await?;

    let mut filtered: Vec<(Option<Timestamp>, ConfluenceActivity)> = search
        .results
        .into_iter()
        .filter_map(|hit| {
            let ts = hit.last_modified.as_deref().and_then(parse_timestamp);
            if let Some(ts) = ts {
                if ts < opts.window.since || ts > opts.window.until {
                    return None;
                }
            }
            Some((ts, confluence_activity(hit)))
        })
        .collect();

    sort_newest_first(&mut filtered);
    let mut items: Vec<ConfluenceActivity> = filtered.into_iter().map(|(_, item)| item).collect();
    let truncated = opts.limit > 0 && items.len() > opts.limit as usize;
    if opts.limit > 0 {
        items.truncate(opts.limit as usize);
    }

    Ok(ConfluenceActivityOutcome {
        items,
        has_more: search.has_more || truncated,
    })
}

/// Converts a Confluence search hit into a [`ConfluenceActivity`].
fn confluence_activity(hit: ConfluenceSearchResult) -> ConfluenceActivity {
    ConfluenceActivity {
        id: hit.id,
        content_type: hit.content_type,
        title: hit.title,
        space_key: (!hit.space_key.is_empty()).then_some(hit.space_key),
        url: hit.url,
        last_modified: hit.last_modified,
        parent_id: hit.parent_id,
        parent_title: hit.parent_title,
    }
}

/// Combines the Jira and Confluence outcomes into an [`ActivityReport`],
/// preserving partial results when one product fails while the other succeeds.
fn assemble_report(
    opts: ValidatedActivityOptions<'_>,
    jira_outcome: Option<Result<JiraActivityOutcome>>,
    confluence_outcome: Option<Result<ConfluenceActivityOutcome>>,
) -> Result<ActivityReport> {
    let (jira_ok, jira_err) = match jira_outcome {
        Some(Ok(res)) => (Some(res), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let (conf_ok, conf_err) = match confluence_outcome {
        Some(Ok(res)) => (Some(res), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };

    if jira_ok.is_none() && conf_ok.is_none() {
        return match (jira_err, conf_err) {
            (Some(j), Some(c)) => bail!(
                "Both Jira and Confluence activity queries failed:\n  Jira: {j:#}\n  Confluence: \
                 {c:#}"
            ),
            (Some(j), None) => Err(j),
            (None, Some(c)) => Err(c),
            (None, None) => unreachable!("at least one source was queried"), // patchcov: coverage ignore-line reason="validate_options always enables at least one source"
        };
    }

    if let Some(err) = &jira_err {
        warnings::report(format!(
            "Jira activity query failed ({err:#}); showing Confluence activity only"
        ));
    }
    if let Some(err) = &conf_err {
        warnings::report(format!(
            "Confluence activity query failed ({err:#}); showing Jira activity only"
        ));
    }

    let user = match (&jira_ok, opts.account_id) {
        (Some(j), _) => Some(j.user.clone()),
        (None, Some(id)) => Some(ActivityUser {
            account_id: Some(id.to_string()),
            display_name: None,
        }),
        (None, None) => None,
    };

    let (jira_issues, worklogs, jira_summary) = match (jira_ok, jira_err) {
        (Some(j), _) => {
            let summary = JiraActivitySourceSummary {
                issues_returned: j.issues.len() as u32,
                issues_has_more: j.issues_has_more,
                worklogs_returned: j.worklogs.len() as u32,
                worklogs_has_more: j.worklogs_has_more,
                error: None,
            };
            (j.issues, j.worklogs, Some(summary))
        }
        (None, Some(err)) => (
            Vec::new(),
            Vec::new(),
            Some(JiraActivitySourceSummary {
                issues_returned: 0,
                issues_has_more: false,
                worklogs_returned: 0,
                worklogs_has_more: false,
                error: Some(format!("{err:#}")),
            }),
        ),
        (None, None) => (Vec::new(), Vec::new(), None),
    };

    let total_time_spent_seconds: u64 = worklogs.iter().map(|w| w.time_spent_seconds).sum();
    let total_time_spent = format_duration_seconds(total_time_spent_seconds);

    let (confluence_content, conf_summary) = match (conf_ok, conf_err) {
        (Some(c), _) => {
            let summary = ConfluenceActivitySourceSummary {
                returned: c.items.len() as u32,
                has_more: c.has_more,
                error: None,
            };
            (c.items, Some(summary))
        }
        (None, Some(err)) => (
            Vec::new(),
            Some(ConfluenceActivitySourceSummary {
                returned: 0,
                has_more: false,
                error: Some(format!("{err:#}")),
            }),
        ),
        (None, None) => (Vec::new(), None),
    };

    Ok(ActivityReport {
        since: opts.window.since,
        until: opts.window.until,
        user,
        jira_issues,
        worklogs,
        total_time_spent_seconds,
        total_time_spent,
        confluence_content,
        sources: ActivitySources {
            jira: jira_summary,
            confluence: conf_summary,
        },
    })
}

/// Stable sort placing dated items newest first and undated items last.
fn sort_newest_first<T>(items: &mut [(Option<Timestamp>, T)]) {
    items.sort_by(|(a, _), (b, _)| match (a, b) {
        (Some(a), Some(b)) => b.cmp(a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
}

/// Extracts a trimmed string custom field value from a [`JiraIssue`].
fn custom_field_str(issue: &JiraIssue, field_id: &str) -> Option<String> {
    issue
        .custom_fields
        .iter()
        .find(|f| f.id == field_id)
        .and_then(|f| f.value.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extracts a trimmed nested string property from a JSON object custom field.
fn custom_field_nested_str(issue: &JiraIssue, field_id: &str, nested_key: &str) -> Option<String> {
    issue
        .custom_fields
        .iter()
        .find(|f| f.id == field_id)
        .and_then(|f| f.value.get(nested_key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extracts the project key from `issue.custom_fields` or falls back to the
/// prefix of `issue.key`.
fn issue_project_key(issue: &JiraIssue) -> Option<String> {
    custom_field_nested_str(issue, "project", "key").or_else(|| {
        issue
            .key
            .split_once('-')
            .map(|(proj, _)| proj.to_string())
            .filter(|proj| !proj.is_empty())
    })
}

/// Builds the web UI browse URL for a Jira issue key.
fn issue_browse_url(instance_url: &str, key: &str) -> Option<String> {
    path_segment("issue key", key.trim())
        .ok()
        .map(|seg| format!("{}/browse/{seg}", instance_url.trim_end_matches('/')))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ALICE_ID: &str = "0123456789abcdef01234567";
    const BOB_ID: &str = "fedcba9876543210fedcba98";

    fn fixed_now() -> Timestamp {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn default_opts() -> ActivityOptions<'static> {
        ActivityOptions {
            since: None,
            until: None,
            sources: &[],
            account_id: None,
            project: None,
            space: None,
            limit: DEFAULT_CLI_LIMIT,
        }
    }

    async fn mount_jql_parse_ok(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(server)
            .await;
    }

    async fn mount_myself(server: &MockServer, account_id: &str, display_name: &str) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accountId": account_id,
                "displayName": display_name,
                "emailAddress": "alice@example.com"
            })))
            .mount(server)
            .await;
    }

    // ── Duration & time-bound parsing ──────────────────────────────

    #[test]
    fn format_duration_seconds_handles_all_units() {
        assert_eq!(format_duration_seconds(0), "0m");
        assert_eq!(format_duration_seconds(45), "45s");
        assert_eq!(format_duration_seconds(60), "1m");
        assert_eq!(format_duration_seconds(90), "1m 30s");
        assert_eq!(format_duration_seconds(3600), "1h");
        assert_eq!(format_duration_seconds(5400), "1h 30m");
        assert_eq!(format_duration_seconds(3665), "1h 1m 5s");
        assert_eq!(format_duration_seconds(90_000), "25h");
    }

    #[test]
    fn parse_time_bound_handles_relative_dates_and_timestamps() {
        let now = fixed_now();
        assert_eq!(
            parse_time_bound_at("30s", now, false).unwrap(),
            "2026-11-30T11:59:30Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("15m", now, false).unwrap(),
            "2026-11-30T11:45:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2h", now, false).unwrap(),
            "2026-11-30T10:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("1d", now, false).unwrap(),
            "2026-11-29T12:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2w", now, false).unwrap(),
            "2026-11-16T12:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2026-11-25", now, false).unwrap(),
            "2026-11-25T00:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2026-11-25", now, true).unwrap(),
            "2026-11-25T23:59:59.999Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            parse_time_bound_at("2026-11-25T10:00:00+02:00", now, false).unwrap(),
            "2026-11-25T08:00:00Z".parse::<Timestamp>().unwrap()
        );

        for bad in ["", "  ", "30", "xh", "5y", "2026-02-30", "999999999999999w"] {
            assert!(parse_time_bound_at(bad, now, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_activity_window_defaults_and_rejects_inverted_range() {
        let now = fixed_now();
        let w = parse_activity_window_at(None, None, now).unwrap();
        assert_eq!(
            w.since,
            "2026-11-29T12:00:00Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(w.until, now);
        assert!(!w.until_explicit);

        // Same-day date range is valid because `until` is end-of-day UTC.
        let same_day =
            parse_activity_window_at(Some("2026-11-25"), Some("2026-11-25"), now).unwrap();
        assert!(same_day.until_explicit);
        assert!(same_day.since < same_day.until);

        // Inverted window fails.
        let err = parse_activity_window_at(Some("2026-11-28"), Some("2026-11-25"), now)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is after until"), "{err}");

        // Bad until fails.
        assert!(parse_activity_window_at(Some("1d"), Some("bogus"), now).is_err());
    }

    // ── Option validation & query builders ─────────────────────────

    #[test]
    fn validate_options_rejects_bad_account_id_and_mismatched_filters() {
        let now = fixed_now();
        let err = validate_options(
            &ActivityOptions {
                account_id: Some("not-an-id"),
                ..default_opts()
            },
            now,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is not an account ID"), "{err}");

        let only_conf = [SearchSource::Confluence];
        let err = validate_options(
            &ActivityOptions {
                sources: &only_conf,
                project: Some("PROJ"),
                ..default_opts()
            },
            now,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("project filter"), "{err}");

        let only_jira = [SearchSource::Jira];
        let err = validate_options(
            &ActivityOptions {
                sources: &only_jira,
                space: Some("ENG"),
                ..default_opts()
            },
            now,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("space filter"), "{err}");

        // Blank optional strings are ignored.
        let blank_opts = ActivityOptions {
            sources: &only_jira,
            account_id: Some("  "),
            space: Some("  "),
            project: Some(" PROJ "),
            ..default_opts()
        };
        let ok = validate_options(&blank_opts, now).unwrap();
        assert_eq!(ok.account_id, None);
        assert_eq!(ok.project, Some("PROJ"));
        assert_eq!(ok.space, None);
        assert!(ActivityOptions {
            account_id: Some(ALICE_ID),
            ..default_opts()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn query_builders_format_and_escape_correctly() {
        assert_eq!(
            build_updated_by_jql(ALICE_ID, "2026-11-28", None, None),
            format!(r#"issuekey IN updatedBy("{ALICE_ID}", "2026-11-28") ORDER BY updated DESC"#)
        );
        assert_eq!(
            build_updated_by_jql(ALICE_ID, "2026-11-28", Some("2026-12-01"), Some("PROJ")),
            format!(
                r#"project = "PROJ" AND issuekey IN updatedBy("{ALICE_ID}", "2026-11-28", "2026-12-01") ORDER BY updated DESC"#
            )
        );
        assert_eq!(
            build_worklog_jql(ALICE_ID, "2026-11-28", None, None),
            format!(
                r#"worklogAuthor = "{ALICE_ID}" AND worklogDate >= "2026-11-28" ORDER BY updated DESC"#
            )
        );
        assert_eq!(
            build_worklog_jql(ALICE_ID, "2026-11-28", Some("2026-12-01"), Some("PROJ")),
            format!(
                r#"project = "PROJ" AND worklogAuthor = "{ALICE_ID}" AND worklogDate >= "2026-11-28" AND worklogDate <= "2026-12-01" ORDER BY updated DESC"#
            )
        );
        assert_eq!(
            build_confluence_activity_cql(None, "2026-11-28", None, None),
            r#"contributor = currentUser() AND lastmodified >= "2026-11-28" ORDER BY lastmodified DESC"#
        );
        assert_eq!(
            build_confluence_activity_cql(
                Some(ALICE_ID),
                "2026-11-28",
                Some("2026-12-01"),
                Some("ENG")
            ),
            format!(
                r#"space = "ENG" AND contributor = "{ALICE_ID}" AND lastmodified >= "2026-11-28" AND lastmodified <= "2026-12-01" ORDER BY lastmodified DESC"#
            )
        );
    }

    // ── Server/DC PAT refusal ──────────────────────────────────────

    #[tokio::test]
    async fn pat_is_refused_before_any_http_request() {
        let server = MockServer::start().await;
        let pat = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let err = fetch_activity(&pat, &default_opts()).await.unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");

        let only_conf = [SearchSource::Confluence];
        let err = fetch_activity(
            &pat,
            &ActivityOptions {
                sources: &only_conf,
                ..default_opts()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── End-to-end wiremock tests ──────────────────────────────────

    #[tokio::test]
    async fn fetch_activity_merges_jira_issues_worklogs_and_confluence() {
        let _now = blog_date::fix_now(fixed_now());
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice").await;
        mount_jql_parse_ok(&server).await;

        // 1. updatedBy search returns 4 issues:
        //    - PROJ-1: has Alice's changelog in window + Bob's changelog + old changelog
        //    - PROJ-2: created by Alice in window (no changelog)
        //    - PROJ-3: comment-only in window (updated in window, no changelog)
        //    - PROJ-4: updated outside window (timezone padding false positive -> dropped)
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("updatedBy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Fix auth",
                            "status": {"name": "In Progress"},
                            "issuetype": {"name": "Bug"},
                            "project": {"key": "PROJ"},
                            "created": "2026-11-20T08:00:00.000+0000",
                            "creator": {"accountId": BOB_ID},
                            "updated": "2026-11-30T10:00:00.000+0000"
                        }
                    },
                    {
                        "key": "PROJ-2",
                        "fields": {
                            "summary": "New task",
                            "status": {"name": "To Do"},
                            "issuetype": {"name": "Task"},
                            "project": {"key": "PROJ"},
                            "created": "2026-11-30T08:30:00.000+0000",
                            "creator": {"accountId": ALICE_ID},
                            "updated": "2026-11-30T08:30:00.000+0000"
                        }
                    },
                    {
                        "key": "PROJ-3",
                        "fields": {
                            "summary": "Commented issue",
                            "status": {"name": "Open"},
                            "issuetype": {"name": "Story"},
                            "updated": "2026-11-29T18:00:00.000+0000"
                        }
                    },
                    {
                        "key": "PROJ-4",
                        "fields": {
                            "summary": "Stale padded issue",
                            "status": {"name": "Done"},
                            "issuetype": {"name": "Task"},
                            "updated": "2026-11-28T20:00:00.000+0000"
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        // 2. Bulk issue ID mapping + bulk changelog fetch (#443)
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"id": "1001", "key": "PROJ-1", "fields": {"summary": "Fix auth"}},
                    {"id": "1002", "key": "PROJ-2", "fields": {"summary": "New task"}},
                    {"id": "1003", "key": "PROJ-3", "fields": {"summary": "Commented issue"}},
                    {"id": "1004", "key": "PROJ-4", "fields": {"summary": "Stale padded issue"}}
                ]
            })))
            .mount(&server)
            .await;

        let ts_in_window_1 = "2026-11-30T09:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let ts_in_window_2 = "2026-11-30T10:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let ts_before_window = "2026-11-28T10:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();

        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueChangeLogs": [
                    {
                        "issueId": "1001",
                        "changeHistories": [
                            {
                                "id": "c3",
                                "author": {"displayName": "Alice", "accountId": ALICE_ID},
                                "created": ts_in_window_2,
                                "items": [{"field": "status", "fromString": "To Do", "toString": "In Progress"}]
                            },
                            {
                                "id": "c2",
                                "author": {"displayName": "Bob", "accountId": BOB_ID},
                                "created": ts_in_window_1,
                                "items": [{"field": "priority", "fromString": "Low", "toString": "High"}]
                            },
                            {
                                "id": "c1",
                                "author": {"displayName": "Alice", "accountId": ALICE_ID},
                                "created": ts_before_window,
                                "items": [{"field": "labels", "fromString": "", "toString": "auth"}]
                            }
                        ]
                    }
                ]
            })))
            .mount(&server)
            .await;

        // 3. Worklog JQL search + per-issue worklogs
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("worklogAuthor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-1",
                    "fields": {"summary": "Fix auth", "project": {"key": "PROJ"}}
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 3,
                "worklogs": [
                    {
                        "id": "w1",
                        "author": {"displayName": "Alice", "accountId": ALICE_ID},
                        "timeSpent": "1h 30m",
                        "timeSpentSeconds": 5400,
                        "started": "2026-11-30T09:30:00.000+0000"
                    },
                    {
                        "id": "w2",
                        "author": {"displayName": "Bob", "accountId": BOB_ID},
                        "timeSpent": "2h",
                        "timeSpentSeconds": 7200,
                        "started": "2026-11-30T10:00:00.000+0000"
                    },
                    {
                        "id": "w3",
                        "author": {"displayName": "Alice", "accountId": ALICE_ID},
                        "timeSpent": "30m",
                        "timeSpentSeconds": 1800,
                        "started": "2026-11-28T09:00:00.000+0000"
                    }
                ]
            })))
            .mount(&server)
            .await;

        // 4. Confluence search returns 2 items (1 in window, 1 outside)
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {
                        "content": {"id": "501", "type": "page", "title": "Auth Design", "space": {"key": "ENG"}},
                        "url": "/spaces/ENG/pages/501/Auth+Design",
                        "lastModified": "2026-11-30T11:00:00.000Z"
                    },
                    {
                        "content": {"id": "502", "type": "page", "title": "Old Doc", "space": {"key": "ENG"}},
                        "url": "/spaces/ENG/pages/502/Old+Doc",
                        "lastModified": "2026-11-28T10:00:00.000Z"
                    }
                ],
                "totalSize": 2,
                "_links": {"base": format!("{}/wiki", server.uri())}
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "alice@example.com", "token").unwrap();
        let report = fetch_activity(&client, &default_opts()).await.unwrap();

        assert_eq!(
            report.user.as_ref().unwrap().account_id.as_deref(),
            Some(ALICE_ID)
        );
        assert_eq!(
            report.user.as_ref().unwrap().display_name.as_deref(),
            Some("Alice")
        );

        // 3 Jira issues kept (PROJ-4 dropped), ordered newest first.
        let issue_keys: Vec<&str> = report.jira_issues.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(issue_keys, ["PROJ-1", "PROJ-2", "PROJ-3"]);
        assert_eq!(report.jira_issues[0].changes.len(), 1);
        assert_eq!(report.jira_issues[0].changes[0].id, "c3");
        assert!(!report.jira_issues[0].created_by_user);
        assert!(report.jira_issues[1].created_by_user);
        assert!(report.jira_issues[2].changes.is_empty());

        // Only Alice's in-window worklog w1 is included.
        assert_eq!(report.worklogs.len(), 1);
        assert_eq!(report.worklogs[0].id, "w1");
        assert_eq!(report.total_time_spent_seconds, 5400);
        assert_eq!(report.total_time_spent, "1h 30m");

        // Only in-window Confluence page 501 is included.
        assert_eq!(report.confluence_content.len(), 1);
        assert_eq!(report.confluence_content[0].id, "501");
        assert_eq!(
            report.confluence_content[0].space_key.as_deref(),
            Some("ENG")
        );
        assert!(!report.any_has_more());
        assert!(!report.is_empty());
    }

    #[tokio::test]
    async fn confluence_only_without_account_id_skips_jira_myself() {
        let _now = blog_date::fix_now(fixed_now());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .and(query_param("excerpt", "none"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "77", "type": "blogpost", "title": "Weekly Update", "space": {"key": "TEAM"}},
                    "lastModified": "2026-11-30T09:00:00.000Z"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "alice@example.com", "token").unwrap();
        let only_conf = [SearchSource::Confluence];
        let report = fetch_activity(
            &client,
            &ActivityOptions {
                sources: &only_conf,
                ..default_opts()
            },
        )
        .await
        .unwrap();

        assert!(report.user.is_none());
        assert!(report.sources.jira.is_none());
        assert_eq!(report.confluence_content.len(), 1);
        assert_eq!(report.confluence_content[0].id, "77");
        // Verify /myself was never called.
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].url.path().ends_with("/wiki/rest/api/search"));
    }

    #[tokio::test]
    async fn partial_and_total_failures_behave_as_specified() {
        let _now = blog_date::fix_now(fixed_now());

        // Case 1: Jira fails (/myself 500), Confluence succeeds -> partial report + warning.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "10", "type": "page", "title": "Spec", "space": {"key": "ENG"}},
                    "lastModified": "2026-11-30T10:00:00.000Z"
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "a@b.com", "tok").unwrap();
        let (res, warns) = warnings::collect(fetch_activity(&client, &default_opts())).await;
        let report = res.unwrap();
        assert_eq!(report.confluence_content.len(), 1);
        assert!(report.sources.jira.as_ref().unwrap().error.is_some());
        assert!(warns
            .iter()
            .any(|w| w.contains("Jira activity query failed")));

        // Case 2: Jira succeeds, Confluence fails -> partial report + warning.
        let server2 = MockServer::start().await;
        mount_jql_parse_ok(&server2).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server2)
            .await;

        let client2 = AtlassianClient::new(&server2.uri(), "a@b.com", "tok").unwrap();
        let (res2, warns2) = warnings::collect(fetch_activity(
            &client2,
            &ActivityOptions {
                account_id: Some(ALICE_ID),
                ..default_opts()
            },
        ))
        .await;
        let report2 = res2.unwrap();
        assert!(report2.is_empty());
        assert!(report2.sources.confluence.as_ref().unwrap().error.is_some());
        assert!(warns2
            .iter()
            .any(|w| w.contains("Confluence activity query failed")));

        // Case 3: Both fail -> Err.
        let server3 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(500).set_body_string("jira down"))
            .mount(&server3)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(500).set_body_string("conf down"))
            .mount(&server3)
            .await;
        let client3 = AtlassianClient::new(&server3.uri(), "a@b.com", "tok").unwrap();
        let err = fetch_activity(&client3, &default_opts()).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Both Jira and Confluence activity queries failed"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn jira_handles_empty_myself_and_subquery_and_changelog_failures() {
        let _now = blog_date::fix_now(fixed_now());

        // Empty accountId from /myself fails Jira.
        let server = MockServer::start().await;
        mount_myself(&server, "", "Alice").await;
        let client = AtlassianClient::new(&server.uri(), "a@b.com", "tok").unwrap();
        let only_jira = [SearchSource::Jira];
        let err = fetch_activity(
            &client,
            &ActivityOptions {
                sources: &only_jira,
                ..default_opts()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("accountId"), "{err}");

        // Worklog JQL fails + bulk changelog fails -> still returns updated issues with warnings.
        let server2 = MockServer::start().await;
        mount_jql_parse_ok(&server2).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("updatedBy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {
                        "key": "PROJ-10",
                        "fields": {
                            "summary": "Still works",
                            "updated": "2026-11-30T10:00:00.000+0000"
                        }
                    },
                    {
                        "key": "PROJ-11",
                        "fields": {
                            "summary": "Second issue",
                            "updated": "2026-11-30T09:00:00.000+0000"
                        }
                    }
                ]
            })))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("worklogAuthor"))
            .respond_with(ResponseTemplate::new(400).set_body_string("time tracking disabled"))
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(500).set_body_string("bulk down"))
            .mount(&server2)
            .await;

        let client2 = AtlassianClient::new(&server2.uri(), "a@b.com", "tok").unwrap();
        let (res, warns) = warnings::collect(fetch_activity(
            &client2,
            &ActivityOptions {
                sources: &only_jira,
                account_id: Some(ALICE_ID),
                limit: 1,
                ..default_opts()
            },
        ))
        .await;
        let report = res.unwrap();
        assert_eq!(report.jira_issues.len(), 1);
        assert_eq!(report.jira_issues[0].key, "PROJ-10");
        assert!(report.sources.jira.as_ref().unwrap().issues_has_more);
        assert!(report.any_has_more());
        assert!(warns
            .iter()
            .any(|w| w.contains("Jira worklog query failed")));
        assert!(warns
            .iter()
            .any(|w| w.contains("Could not fetch bulk Jira changelogs")));
    }

    #[tokio::test]
    async fn jira_handles_updated_by_failure_and_per_issue_worklog_failure() {
        let _now = blog_date::fix_now(fixed_now());
        let server = MockServer::start().await;
        mount_jql_parse_ok(&server).await;

        // updatedBy fails, worklog succeeds for PROJ-1 and fails for PROJ-2.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("updatedBy"))
            .respond_with(ResponseTemplate::new(500).set_body_string("updatedBy err"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("worklogAuthor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"key": "PROJ-1", "fields": {"summary": "One"}},
                    {"key": "PROJ-2", "fields": {"summary": "Two"}}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 2,
                "worklogs": [
                    {
                        "id": "w1",
                        "author": {"displayName": "Alice", "accountId": ALICE_ID},
                        "timeSpent": "30m",
                        "timeSpentSeconds": 1800,
                        "started": "2026-11-30T10:00:00.000+0000"
                    },
                    {
                        "id": "w2",
                        "author": {"displayName": "Alice", "accountId": ALICE_ID},
                        "timeSpent": "1h",
                        "timeSpentSeconds": 3600,
                        "started": "2026-11-30T11:00:00.000+0000"
                    }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2/worklog"))
            .respond_with(ResponseTemplate::new(404).set_body_string("gone"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "a@b.com", "tok").unwrap();
        let only_jira = [SearchSource::Jira];
        let (res, warns) = warnings::collect(fetch_activity(
            &client,
            &ActivityOptions {
                sources: &only_jira,
                account_id: Some(ALICE_ID),
                limit: 1,
                ..default_opts()
            },
        ))
        .await;
        let report = res.unwrap();
        assert!(report.jira_issues.is_empty());
        assert_eq!(report.worklogs.len(), 1);
        assert_eq!(report.worklogs[0].id, "w2"); // newest first
        assert!(report.sources.jira.as_ref().unwrap().worklogs_has_more);
        assert!(warns
            .iter()
            .any(|w| w.contains("Jira updated-issues query failed")));
        assert!(warns
            .iter()
            .any(|w| w.contains("Could not read worklogs for PROJ-2")));

        // Both Jira subqueries fail -> Err.
        let server_fail = MockServer::start().await;
        mount_jql_parse_ok(&server_fail).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server_fail)
            .await;
        let client_fail = AtlassianClient::new(&server_fail.uri(), "a@b.com", "tok").unwrap();
        let err = fetch_activity(
            &client_fail,
            &ActivityOptions {
                sources: &only_jira,
                account_id: Some(ALICE_ID),
                ..default_opts()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Jira activity queries failed"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn confluence_only_failure_and_truncation_and_undated_sorting() {
        let _now = blog_date::fix_now(fixed_now());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    {
                        "content": {"id": "1", "type": "page", "title": "Undated", "space": {"key": "ENG"}}
                    },
                    {
                        "content": {"id": "2", "type": "page", "title": "Newer", "space": {"key": "ENG"}},
                        "lastModified": "2026-11-30T11:00:00.000Z"
                    },
                    {
                        "content": {"id": "3", "type": "page", "title": "Older", "space": {"key": "ENG"}},
                        "lastModified": "2026-11-30T08:00:00.000Z"
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "a@b.com", "tok").unwrap();
        let only_conf = [SearchSource::Confluence];
        let report = fetch_activity(
            &client,
            &ActivityOptions {
                sources: &only_conf,
                limit: 2,
                ..default_opts()
            },
        )
        .await
        .unwrap();
        let ids: Vec<&str> = report
            .confluence_content
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["2", "3"]);
        assert!(report.sources.confluence.as_ref().unwrap().has_more);
        assert!(report.any_has_more());

        // Single-source Confluence error propagates directly.
        let server_err = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(500).set_body_string("err"))
            .mount(&server_err)
            .await;
        let client_err = AtlassianClient::new(&server_err.uri(), "a@b.com", "tok").unwrap();
        assert!(fetch_activity(
            &client_err,
            &ActivityOptions {
                sources: &only_conf,
                ..default_opts()
            },
        )
        .await
        .is_err());
    }

    #[test]
    fn sort_newest_first_orders_dated_before_undated() {
        let t1 = "2026-11-30T08:00:00Z".parse::<Timestamp>().unwrap();
        let t2 = "2026-11-30T10:00:00Z".parse::<Timestamp>().unwrap();
        let mut items = vec![
            (None, "u1"),
            (Some(t1), "old"),
            (None, "u2"),
            (Some(t2), "new"),
        ];
        sort_newest_first(&mut items);
        let labels: Vec<&str> = items.into_iter().map(|(_, s)| s).collect();
        assert_eq!(labels, ["new", "old", "u1", "u2"]);
    }

    #[tokio::test]
    async fn unlimited_limit_zero_and_missing_bulk_issue_and_bad_worklog_ts() {
        let _now = blog_date::fix_now(fixed_now());
        let server = MockServer::start().await;
        mount_jql_parse_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("updatedBy"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-99",
                    "fields": {
                        "summary": "Missing from bulkfetch",
                        "updated": "2026-11-30T10:00:00.000+0000"
                    }
                }]
            })))
            .mount(&server)
            .await;

        // issue/bulkfetch returns empty -> BulkOutcome::Failed warning for PROJ-99.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_string_contains("worklogAuthor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-99",
                    "fields": {"summary": "Missing from bulkfetch"}
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-99/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "worklogs": [{
                    "id": "w-bad",
                    "author": {"displayName": "Alice", "accountId": ALICE_ID},
                    "timeSpent": "1h",
                    "timeSpentSeconds": 3600,
                    "started": "not-a-timestamp"
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "a@b.com", "tok").unwrap();
        let (res, warns) = warnings::collect(fetch_activity(
            &client,
            &ActivityOptions {
                since: Some("2026-11-29"),
                until: Some("2026-11-30"),
                account_id: Some(ALICE_ID),
                limit: 0,
                ..default_opts()
            },
        ))
        .await;
        let report = res.unwrap();
        assert_eq!(report.jira_issues.len(), 1);
        assert!(report.worklogs.is_empty());
        assert!(warns
            .iter()
            .any(|w| w.contains("Could not read changelog for PROJ-99")));
    }
}
