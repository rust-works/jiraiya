//! Cross-issue JIRA Cloud timesheets: worklogs across issues for a user (or all
//! users) over a calendar date range, with totals (rust-works/jiraiya#456).
//!
//! Uses JQL (`POST /rest/api/3/search/jql` with `fields: ["summary", "worklog"]`)
//! to find candidate issues and reuses inline worklogs whenever Jira returns all
//! of an issue's worklogs (issues with at most 20 worklogs). When an issue has
//! more worklogs or omits the inline `worklog` field, its worklogs are fetched
//! concurrently via paginated `GET /rest/api/3/issue/{key}/worklog` with
//! `startedAfter` and `startedBefore`.
//!
//! Because Jira evaluates JQL `worklogAuthor` and `worklogDate` independently on
//! each issue (not paired on the same worklog entry) and uses its own time-zone
//! handling, the JQL pre-filter widens the date window by one day on each side
//! and every individual worklog is filtered locally against the exact half-open
//! instant range `[from 00:00, (to + 1d) 00:00)` in the caller's Jira profile
//! time zone and exact author account ID.
//!
//! Server and Data Center are not supported; requests using a personal access
//! token are refused before anything is sent.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use futures::stream::{self, StreamExt, TryStreamExt};
use jiff::civil::Date;
use jiff::fmt::temporal::{Pieces, PiecesOffset};
use jiff::tz::{Offset, TimeZone};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::atlassian::account_id::is_account_id;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{
    JiraReportedVisibility, JiraUserSearchResult, JiraWorklogEntry, JiraWorklogResponse,
};
use crate::atlassian::query_literal::jql_literal;
use crate::atlassian::warnings;

/// Default maximum number of candidate issues scanned by a timesheet query.
/// `0` means unlimited.
pub const DEFAULT_TIMESHEET_MAX_ISSUES: u32 = 500;

/// Issues fetched per `POST /rest/api/3/search/jql` page.
const SEARCH_PAGE_SIZE: u32 = 100;

/// Worklogs requested per `GET /rest/api/3/issue/{key}/worklog` page (Jira's
/// maximum).
const WORKLOG_PAGE_SIZE: u32 = 5000;

/// Maximum concurrent per-issue worklog fetches when an issue's inline worklogs
/// are truncated or omitted.
const CONCURRENT_WORKLOG_READS: usize = 4;

/// Parses a `YYYY-MM-DD` calendar date for `--from` / `--to`.
///
/// # Errors
///
/// Returns an error message when `input` is not a valid `YYYY-MM-DD` calendar
/// date.
pub fn parse_timesheet_date(input: &str) -> Result<Date, String> {
    let text = input.trim();
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped
        .then(|| text.parse::<Date>().ok())
        .flatten()
        .ok_or_else(|| format!("invalid date {input:?}: expected YYYY-MM-DD, such as 2026-04-01"))
}

/// Formats a duration in seconds into unambiguous hours, minutes, and seconds
/// (e.g., `2h 30m`, `45s`, `0m`).
///
/// Totals are never converted to Jira days or weeks because working hours per
/// day vary across Jira sites.
#[must_use]
pub fn format_duration(seconds: u64) -> String {
    if seconds == 0 {
        return "0m".to_string();
    }
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    let mut parts = Vec::with_capacity(3);
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

/// Parameters for building a cross-issue Jira Cloud timesheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimesheetQuery {
    /// Start date, inclusive (`YYYY-MM-DD`).
    pub from: Date,
    /// End date, inclusive (`YYYY-MM-DD`). `None` defaults to today in the
    /// resolved time zone.
    pub to: Option<Date>,
    /// User selector: `None` or `"me"` (case-insensitive) for the authenticated
    /// caller, `"all"` (case-insensitive) for every user, an Atlassian account
    /// ID, or a display name or email resolved via Jira user search.
    pub user: Option<String>,
    /// Optional project key narrowing candidate issues.
    pub project: Option<String>,
    /// Optional additional JQL filter (conditions only, without `ORDER BY`).
    pub jql: Option<String>,
    /// Maximum candidate issues to scan (`0` for unlimited; defaults to
    /// [`DEFAULT_TIMESHEET_MAX_ISSUES`]).
    pub max_issues: u32,
}

impl TimesheetQuery {
    /// Creates a query for `from` through today for the authenticated user,
    /// with the default issue scan cap.
    #[must_use]
    pub fn new(from: Date) -> Self {
        Self {
            from,
            to: None,
            user: None,
            project: None,
            jql: None,
            max_issues: DEFAULT_TIMESHEET_MAX_ISSUES,
        }
    }
}

/// The resolved user filter on a [`JiraTimesheet`] when narrowed to one user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimesheetUser {
    /// Atlassian account ID.
    pub account_id: String,
    /// Display name, when known from `/myself` or user search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// A single worklog entry on a [`JiraTimesheet`].
#[derive(Debug, Clone, Serialize)]
pub struct TimesheetEntry {
    /// Calendar date (`YYYY-MM-DD`) of `started` in the timesheet's `time_zone`.
    pub date: String,
    /// ISO 8601 start timestamp as returned by Jira.
    pub started: String,
    /// Issue key (e.g., `PROJ-123`).
    pub issue_key: String,
    /// Issue summary.
    pub issue_summary: String,
    /// Worklog ID.
    pub worklog_id: String,
    /// Author display name.
    pub author: String,
    /// Author account ID, when Jira provides one.
    pub author_account_id: Option<String>,
    /// Time spent in Jira's human-readable format (e.g., `"2h 30m"`).
    pub time_spent: String,
    /// Time spent in seconds.
    pub time_spent_seconds: u64,
    /// Comment rendered as JFM markdown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Set instead of `comment` when a worklog comment could not be rendered as
    /// JFM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_unrendered: Option<String>,
    /// Visibility restriction on the worklog, when restricted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<JiraReportedVisibility>,
}

/// Aggregated time logged on a single issue in a [`JiraTimesheet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimesheetIssueTotal {
    /// Issue key.
    pub issue_key: String,
    /// Issue summary.
    pub issue_summary: String,
    /// Total time spent on this issue in seconds.
    pub total_seconds: u64,
    /// Human-readable total (hours/minutes/seconds).
    pub total_time_spent: String,
    /// Number of worklog entries on this issue.
    pub entry_count: usize,
}

/// Aggregated time logged on a single calendar date in a [`JiraTimesheet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimesheetDateTotal {
    /// Calendar date (`YYYY-MM-DD`) in the timesheet's `time_zone`.
    pub date: String,
    /// Total time spent on this date in seconds.
    pub total_seconds: u64,
    /// Human-readable total (hours/minutes/seconds).
    pub total_time_spent: String,
    /// Number of worklog entries on this date.
    pub entry_count: usize,
}

/// Aggregated time logged by a single author in a [`JiraTimesheet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimesheetAuthorTotal {
    /// Author display name.
    pub author: String,
    /// Author account ID, when Jira provides one.
    pub author_account_id: Option<String>,
    /// Total time spent by this author in seconds.
    pub total_seconds: u64,
    /// Human-readable total (hours/minutes/seconds).
    pub total_time_spent: String,
    /// Number of worklog entries by this author.
    pub entry_count: usize,
}

/// Cross-issue worklog timesheet returned by [`AtlassianClient::get_timesheet`].
#[derive(Debug, Clone, Serialize)]
pub struct JiraTimesheet {
    /// Start date, inclusive (`YYYY-MM-DD`).
    pub from: String,
    /// End date, inclusive (`YYYY-MM-DD`).
    pub to: String,
    /// IANA time zone used to interpret date boundaries and group entries by
    /// date (the caller's Jira profile time zone, or `UTC` when unavailable).
    pub time_zone: String,
    /// Resolved user filter; absent when querying all users.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<TimesheetUser>,
    /// The JQL query used to discover candidate issues.
    pub jql: String,
    /// Grand total time spent across all matching entries, in seconds.
    pub total_seconds: u64,
    /// Grand total formatted in hours, minutes, and seconds.
    pub total_time_spent: String,
    /// Number of matching worklog entries.
    pub entry_count: usize,
    /// Number of distinct issues with at least one matching worklog entry.
    pub issue_count: usize,
    /// Number of candidate issues returned by the JQL search and scanned.
    pub issues_scanned: u32,
    /// Whether `max_issues` cut the candidate issue scan short, so totals may
    /// be incomplete.
    pub has_more: bool,
    /// Subtotals per issue, sorted by `issue_key`.
    pub by_issue: Vec<TimesheetIssueTotal>,
    /// Subtotals per calendar date, sorted chronologically.
    pub by_date: Vec<TimesheetDateTotal>,
    /// Subtotals per author, sorted by author display name and account ID.
    pub by_author: Vec<TimesheetAuthorTotal>,
    /// Matching worklog entries, sorted chronologically by `started`.
    pub entries: Vec<TimesheetEntry>,
}

/// Wire shape of `GET /rest/api/3/myself` fields needed for a timesheet.
#[derive(Deserialize)]
struct MyselfProfile {
    #[serde(rename = "accountId", default)]
    account_id: String,
    #[serde(rename = "displayName", default)]
    display_name: String,
    #[serde(rename = "timeZone", default)]
    time_zone: Option<String>,
}

/// Wire shape of one page of `POST /rest/api/3/search/jql` for timesheets.
#[derive(Deserialize)]
struct TimesheetSearchResponse {
    #[serde(default)]
    issues: Vec<TimesheetSearchIssue>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

/// One candidate issue returned by `POST /rest/api/3/search/jql`.
#[derive(Deserialize)]
struct TimesheetSearchIssue {
    key: String,
    #[serde(default)]
    fields: TimesheetSearchFields,
}

/// Fields requested on candidate issues.
#[derive(Deserialize, Default)]
struct TimesheetSearchFields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    worklog: Option<JiraWorklogResponse>,
}

/// Candidate issue with optional complete inline worklogs.
struct CandidateIssue {
    key: String,
    summary: String,
    inline_worklogs: Option<Vec<JiraWorklogEntry>>,
}

/// Resolved author filter for local worklog matching and JQL generation.
enum TargetUser {
    All,
    Single(TimesheetUser),
}

impl TargetUser {
    fn account_id(&self) -> Option<&str> {
        match self {
            Self::All => None,
            Self::Single(user) => Some(user.account_id.as_str()),
        }
    }

    fn into_option(self) -> Option<TimesheetUser> {
        match self {
            Self::All => None,
            Self::Single(user) => Some(user),
        }
    }
}

/// Current instant. Tests see a fixed instant via `fix_now` so omitting
/// `--to` never depends on the wall clock.
fn now() -> Timestamp {
    #[cfg(test)]
    if let Some(fixed) = FIXED_NOW.with(std::cell::Cell::get) {
        return fixed;
    }
    Timestamp::now()
}

/// Default fixed test instant: `2026-04-16T12:00:00Z`.
#[cfg(test)]
const TEST_NOW: Timestamp = Timestamp::constant(1_776_340_800, 0);

#[cfg(test)]
thread_local! {
    static FIXED_NOW: std::cell::Cell<Option<Timestamp>> =
        const { std::cell::Cell::new(Some(TEST_NOW)) };
}

/// Fixes [`now`] on the current thread until the returned guard is dropped.
#[cfg(test)]
pub(crate) fn fix_now(at: Timestamp) -> FixedNow {
    FIXED_NOW.with(|cell| cell.set(Some(at)));
    FixedNow
}

/// Restores [`now`] to [`TEST_NOW`] on drop.
#[cfg(test)]
pub(crate) struct FixedNow;

#[cfg(test)]
impl Drop for FixedNow {
    fn drop(&mut self) {
        FIXED_NOW.with(|cell| cell.set(Some(TEST_NOW)));
    }
}

/// Returns `true` when `jql` contains a top-level `ORDER BY` clause outside
/// string literals and parentheses.
pub(crate) fn has_top_level_order_by(jql: &str) -> bool {
    let bytes = jql.as_bytes();
    let mut i = 0;
    let mut depth: usize = 0;
    let mut quote: Option<u8> = None;
    let mut prev_word = false;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                quote = Some(b);
                prev_word = false;
                i += 1;
            }
            b'(' => {
                depth += 1;
                prev_word = false;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                prev_word = false;
                i += 1;
            }
            _ if depth == 0 && !prev_word && starts_with_keyword(&bytes[i..], b"ORDER") => {
                let mut j = i + 5;
                let mut saw_space = false;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    saw_space = true;
                    j += 1;
                }
                if saw_space && starts_with_keyword(&bytes[j..], b"BY") {
                    return true;
                }
                prev_word = true;
                i += 1;
            }
            _ => {
                prev_word = is_word_byte(b);
                i += 1;
            }
        }
    }
    false
}

/// Whether `b` can be part of a JQL identifier or keyword.
const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `slice` starts with ASCII keyword `kw` followed by a non-word byte
/// (or end of input).
fn starts_with_keyword(slice: &[u8], kw: &[u8]) -> bool {
    slice.len() >= kw.len()
        && slice[..kw.len()].eq_ignore_ascii_case(kw)
        && slice.get(kw.len()).is_none_or(|&next| !is_word_byte(next))
}

/// Parses a Jira worklog `started` string into an exact [`Timestamp`].
fn parse_worklog_started_instant(started: &str, zone: &TimeZone) -> Option<Timestamp> {
    let pieces = Pieces::parse(started.trim()).ok()?;
    let Some(time) = pieces.time() else {
        return pieces
            .date()
            .to_zoned_datetime(zone.clone())
            .ok()?
            .start_of_day()
            .ok()
            .map(|zoned| zoned.timestamp());
    };
    let datetime = pieces.date().to_datetime(time);
    match pieces.offset() {
        Some(PiecesOffset::Zulu) => Offset::UTC.to_timestamp(datetime).ok(),
        Some(PiecesOffset::Numeric(numeric)) => numeric.offset().to_timestamp(datetime).ok(),
        None => zone.to_ambiguous_timestamp(datetime).compatible().ok(),
        Some(_) => None, // patchcov: coverage ignore-line reason="jiff's PiecesOffset is non_exhaustive; it has no other variant to parse"
    }
}

/// Builds the JQL pre-filter for candidate issues.
///
/// Widens the date window by one calendar day on each side so differences
/// between Jira's JQL `worklogDate` evaluation time zone and worklog offsets
/// never exclude boundary worklogs before local exact filtering.
fn build_timesheet_jql(
    from: Date,
    to: Date,
    user_account_id: Option<&str>,
    project: Option<&str>,
    extra_jql: Option<&str>,
) -> String {
    let jql_from = from.yesterday().unwrap_or(from);
    let jql_to = to.tomorrow().unwrap_or(to);

    let mut clauses = vec![
        format!("worklogDate >= {}", jql_literal(&jql_from.to_string())),
        format!("worklogDate <= {}", jql_literal(&jql_to.to_string())),
    ];
    if let Some(account_id) = user_account_id {
        clauses.push(format!("worklogAuthor = {}", jql_literal(account_id)));
    }
    if let Some(project) = project {
        clauses.push(format!("project = {}", jql_literal(project)));
    }
    if let Some(extra) = extra_jql {
        clauses.push(format!("({extra})"));
    }
    clauses.join(" AND ")
}

/// Resolves the caller's Jira profile time zone, falling back to UTC if none is
/// set or if the IANA name is unrecognized (reporting a warning in the latter
/// case).
fn resolve_time_zone(raw_zone: Option<&str>) -> (TimeZone, String) {
    let Some(name) = raw_zone.map(str::trim).filter(|name| !name.is_empty()) else {
        return (TimeZone::UTC, "UTC".to_string());
    };
    if let Ok(zone) = TimeZone::get(name) {
        (zone, name.to_string())
    } else {
        warnings::report(format!(
            "your Jira profile's time zone {name:?} is not known here; using UTC for \
             timesheet date boundaries"
        ));
        (TimeZone::UTC, "UTC".to_string())
    }
}

/// Validates a non-blank optional string parameter, returning `Ok(None)` when
/// absent, `Ok(Some(trimmed))` when non-blank, and an error when explicitly
/// blank.
fn check_optional_non_blank<'a>(name: &str, value: Option<&'a str>) -> Result<Option<&'a str>> {
    match value {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("{name} must not be blank");
            }
            Ok(Some(trimmed))
        }
    }
}

/// Formats ambiguous user lookup candidates for error messages.
fn format_user_candidates(users: &[&JiraUserSearchResult]) -> String {
    users
        .iter()
        .map(|user| {
            let name = user.display_name.as_deref().unwrap_or("(no name)");
            let email = match user.email_address.as_deref() {
                Some(email) if !email.is_empty() => format!(" <{email}>"),
                _ => String::new(),
            };
            let inactive = if user.active { "" } else { " [inactive]" };
            format!("{name}{email}{inactive} (account ID {})", user.account_id)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Exact case-insensitive matches on display name, email, or account ID.
/// Includes inactive accounts so historical timesheets work.
fn exact_user_matches<'a>(
    users: &'a [JiraUserSearchResult],
    query: &str,
) -> Vec<&'a JiraUserSearchResult> {
    let wanted = query.to_lowercase();
    let same = |value: Option<&str>| value.is_some_and(|v| v.to_lowercase() == wanted);
    users
        .iter()
        .filter(|u| {
            same(u.display_name.as_deref())
                || same(u.email_address.as_deref())
                || u.account_id == query
        })
        .collect()
}

/// Builds per-issue, per-date, and per-author totals from sorted entries.
fn aggregate_totals(
    entries: &[TimesheetEntry],
) -> (
    u64,
    Vec<TimesheetIssueTotal>,
    Vec<TimesheetDateTotal>,
    Vec<TimesheetAuthorTotal>,
) {
    let mut total_seconds: u64 = 0;
    let mut issue_map: BTreeMap<&str, (&str, u64, usize)> = BTreeMap::new();
    let mut date_map: BTreeMap<&str, (u64, usize)> = BTreeMap::new();
    let mut author_map: BTreeMap<(&str, Option<&str>), (u64, usize)> = BTreeMap::new();

    for entry in entries {
        total_seconds = total_seconds.saturating_add(entry.time_spent_seconds);

        let issue_acc = issue_map
            .entry(&entry.issue_key)
            .or_insert((&entry.issue_summary, 0, 0));
        issue_acc.1 = issue_acc.1.saturating_add(entry.time_spent_seconds);
        issue_acc.2 += 1;

        let date_acc = date_map.entry(&entry.date).or_insert((0, 0));
        date_acc.0 = date_acc.0.saturating_add(entry.time_spent_seconds);
        date_acc.1 += 1;

        let author_acc = author_map
            .entry((&entry.author, entry.author_account_id.as_deref()))
            .or_insert((0, 0));
        author_acc.0 = author_acc.0.saturating_add(entry.time_spent_seconds);
        author_acc.1 += 1;
    }

    let by_issue = issue_map
        .into_iter()
        .map(
            |(issue_key, (issue_summary, seconds, entry_count))| TimesheetIssueTotal {
                issue_key: issue_key.to_string(),
                issue_summary: issue_summary.to_string(),
                total_seconds: seconds,
                total_time_spent: format_duration(seconds),
                entry_count,
            },
        )
        .collect();

    let by_date = date_map
        .into_iter()
        .map(|(date, (seconds, entry_count))| TimesheetDateTotal {
            date: date.to_string(),
            total_seconds: seconds,
            total_time_spent: format_duration(seconds),
            entry_count,
        })
        .collect();

    let by_author = author_map
        .into_iter()
        .map(
            |((author, account_id), (seconds, entry_count))| TimesheetAuthorTotal {
                author: author.to_string(),
                author_account_id: account_id.map(str::to_string),
                total_seconds: seconds,
                total_time_spent: format_duration(seconds),
                entry_count,
            },
        )
        .collect();

    (total_seconds, by_issue, by_date, by_author)
}

impl AtlassianClient {
    /// Builds a cross-issue worklog timesheet for a user (or all users) over
    /// the calendar date range in `query`.
    ///
    /// # Errors
    ///
    /// Returns an error when the client targets Server/Data Center, when
    /// `query` has an invalid date range or blank filter or `ORDER BY` in
    /// `jql`, when user resolution fails, or when any Jira API request fails.
    pub async fn get_timesheet(&self, query: &TimesheetQuery) -> Result<JiraTimesheet> {
        self.require_jira_cloud("Building a Jira timesheet", ServerDcGap::RichText)?;

        // Validate purely local inputs before sending any request.
        if let Some(to) = query.to {
            if query.from > to {
                bail!("start date ({}) is after end date ({to})", query.from);
            }
        }
        let user_arg = check_optional_non_blank("user", query.user.as_deref())?;
        let project = check_optional_non_blank("project", query.project.as_deref())?;
        let extra_jql = check_optional_non_blank("jql", query.jql.as_deref())?;
        if let Some(jql) = extra_jql {
            if has_top_level_order_by(jql) {
                bail!(
                    "jql takes filter conditions only, without ORDER BY; timesheet sorts its own \
                     results"
                );
            }
        }

        // Read the caller's profile once for both time zone and default `me`
        // identity.
        let myself = self.get_myself_profile().await?;
        let (zone, time_zone) = resolve_time_zone(myself.time_zone.as_deref());

        let to = if let Some(to) = query.to {
            to
        } else {
            let today = zone.to_datetime(now()).date();
            if query.from > today {
                bail!(
                    "start date ({}) is after today ({today}) in {time_zone}; pass an end \
                     date (`--to`, MCP `to`) to query future dates",
                    query.from
                );
            }
            today
        };

        let target_user = self.resolve_timesheet_user(user_arg, &myself).await?;

        let start_instant = query
            .from
            .to_zoned_datetime(zone.clone())
            .context("Failed to compute timesheet start instant")?
            .start_of_day()
            .context("Failed to compute start of start date")?
            .timestamp();
        let next_day = to
            .tomorrow()
            .context("End date is past the maximum representable date")?;
        let end_exclusive = next_day
            .to_zoned_datetime(zone.clone())
            .context("Failed to compute timesheet end instant")?
            .start_of_day()
            .context("Failed to compute start of day after end date")?
            .timestamp();

        let jql = build_timesheet_jql(query.from, to, target_user.account_id(), project, extra_jql);
        self.validate_jql(&jql).await?;

        let (candidates, has_more) = self
            .search_timesheet_candidates(&jql, query.max_issues)
            .await?;
        let issues_scanned = u32::try_from(candidates.len()).unwrap_or(u32::MAX);

        let worklogs_by_issue = self
            .collect_candidate_worklogs(candidates, start_instant, end_exclusive)
            .await?;

        let expected_author = target_user.account_id();
        let mut dated_entries: Vec<(Timestamp, TimesheetEntry)> = Vec::new();
        for (issue_key, issue_summary, raw_worklogs) in worklogs_by_issue {
            for raw in raw_worklogs {
                let Some(started_raw) = raw.started.as_deref() else {
                    warnings::report(format!(
                        "worklog {} on {issue_key} has no start time and was skipped",
                        raw.id
                    ));
                    continue;
                };
                let Some(instant) = parse_worklog_started_instant(started_raw, &zone) else {
                    warnings::report(format!(
                        "worklog {} on {issue_key} has an unparseable start time \
                         {started_raw:?} and was skipped",
                        raw.id
                    ));
                    continue;
                };
                if instant < start_instant || instant >= end_exclusive {
                    continue;
                }
                if let Some(wanted_id) = expected_author {
                    let author_id = raw
                        .author
                        .as_ref()
                        .and_then(|author| author.account_id.as_deref());
                    if author_id != Some(wanted_id) {
                        continue;
                    }
                }
                let wl = Self::worklog_from_entry(&issue_key, raw);
                let date = zone.to_datetime(instant).date().to_string();
                dated_entries.push((
                    instant,
                    TimesheetEntry {
                        date,
                        started: wl.started,
                        issue_key: issue_key.clone(),
                        issue_summary: issue_summary.clone(),
                        worklog_id: wl.id,
                        author: wl.author,
                        author_account_id: wl.author_account_id,
                        time_spent: wl.time_spent,
                        time_spent_seconds: wl.time_spent_seconds,
                        comment: wl.comment,
                        comment_unrendered: wl.comment_unrendered,
                        visibility: wl.visibility,
                    },
                ));
            }
        }

        dated_entries.sort_by(|(ts_a, a), (ts_b, b)| {
            ts_a.cmp(ts_b)
                .then_with(|| a.issue_key.cmp(&b.issue_key))
                .then_with(|| a.worklog_id.cmp(&b.worklog_id))
        });

        let entries: Vec<TimesheetEntry> = dated_entries.into_iter().map(|(_, e)| e).collect();
        let (total_seconds, by_issue, by_date, by_author) = aggregate_totals(&entries);
        let entry_count = entries.len();
        let issue_count = by_issue.len();

        Ok(JiraTimesheet {
            from: query.from.to_string(),
            to: to.to_string(),
            time_zone,
            user: target_user.into_option(),
            jql,
            total_seconds,
            total_time_spent: format_duration(total_seconds),
            entry_count,
            issue_count,
            issues_scanned,
            has_more,
            by_issue,
            by_date,
            by_author,
            entries,
        })
    }

    /// Reads the caller's Jira Cloud profile (`GET /rest/api/3/myself`).
    async fn get_myself_profile(&self) -> Result<MyselfProfile> {
        let url = self.jira_api_url("myself");
        let response = self
            .get_json(&url)
            .await
            .context("Failed to read your Jira profile")?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse your Jira profile",
        )
        .await
    }

    /// Resolves `user_arg` into a [`TargetUser`].
    async fn resolve_timesheet_user(
        &self,
        user_arg: Option<&str>,
        myself: &MyselfProfile,
    ) -> Result<TargetUser> {
        let Some(who) = user_arg else {
            return myself_target_user(myself);
        };
        if who.eq_ignore_ascii_case("me") {
            return myself_target_user(myself);
        }
        if who.eq_ignore_ascii_case("all") {
            return Ok(TargetUser::All);
        }
        if is_account_id(who) {
            return Ok(TargetUser::Single(TimesheetUser {
                account_id: who.to_string(),
                display_name: None,
            }));
        }

        let found = self
            .search_jira_users(who, 0)
            .await
            .with_context(|| format!("Failed to look up user {who:?}"))?;
        let matches = exact_user_matches(&found.users, who);
        match matches.as_slice() {
            [user] => Ok(TargetUser::Single(TimesheetUser {
                account_id: user.account_id.clone(),
                display_name: user.display_name.clone(),
            })),
            [] => bail!(
                "user {who:?} matched no Jira user by exact display name or email; pass their \
                 account ID instead (`jira user search`, MCP `jira_user_search`, finds it)"
            ),
            several => bail!(
                "user {who:?} matched {} Jira users: {}. Pass the account ID instead",
                several.len(),
                format_user_candidates(several)
            ),
        }
    }

    /// Paginates `POST /rest/api/3/search/jql` for candidate issues, up to
    /// `max_issues` (`0` for unlimited).
    async fn search_timesheet_candidates(
        &self,
        jql: &str,
        max_issues: u32,
    ) -> Result<(Vec<CandidateIssue>, bool)> {
        let url = format!("{}/rest/api/3/search/jql", self.instance_url());
        let effective_limit = if max_issues == 0 {
            u32::MAX
        } else {
            max_issues
        };
        let mut candidates = Vec::new();
        let mut next_token: Option<String> = None;

        loop {
            let remaining = effective_limit.saturating_sub(candidates.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(SEARCH_PAGE_SIZE);
            let mut body = serde_json::json!({
                "jql": jql,
                "maxResults": page_size,
                "fields": ["summary", "worklog"],
            });
            if let Some(ref token) = next_token {
                body["nextPageToken"] = serde_json::Value::String(token.clone());
            }

            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to search candidate issues for timesheet")?;
            let page: TimesheetSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse timesheet issue search response",
            )
            .await?;

            let page_count = page.issues.len();
            for issue in page.issues {
                let inline_worklogs = issue
                    .fields
                    .worklog
                    .filter(|wl| wl.worklogs.len() >= wl.total as usize)
                    .map(|wl| wl.worklogs);
                candidates.push(CandidateIssue {
                    key: issue.key,
                    summary: issue.fields.summary.unwrap_or_default(),
                    inline_worklogs,
                });
            }

            next_token = page.next_page_token.filter(|_| page_count > 0);
            if next_token.is_none() {
                break;
            }
        }

        let has_more = next_token.is_some();
        Ok((candidates, has_more))
    }

    /// Resolves worklogs for all candidate issues, reusing complete inline
    /// worklogs and fetching truncated/omitted ones concurrently.
    async fn collect_candidate_worklogs(
        &self,
        candidates: Vec<CandidateIssue>,
        start_instant: Timestamp,
        end_exclusive: Timestamp,
    ) -> Result<Vec<(String, String, Vec<JiraWorklogEntry>)>> {
        stream::iter(candidates)
            .map(|candidate| async move {
                let worklogs = match candidate.inline_worklogs {
                    Some(inline) => inline,
                    None => {
                        self.get_issue_worklogs_in_window(
                            &candidate.key,
                            start_instant,
                            end_exclusive,
                        )
                        .await?
                    }
                };
                Ok::<_, anyhow::Error>((candidate.key, candidate.summary, worklogs))
            })
            .buffered(CONCURRENT_WORKLOG_READS)
            .try_collect()
            .await
    }

    /// Paginates `GET /rest/api/3/issue/{key}/worklog` across all pages in the
    /// requested instant window.
    async fn get_issue_worklogs_in_window(
        &self,
        key: &str,
        start_instant: Timestamp,
        end_exclusive: Timestamp,
    ) -> Result<Vec<JiraWorklogEntry>> {
        let base_url = format!(
            "{}/worklog",
            self.jira_api_url(&format!(
                "issue/{}",
                crate::atlassian::request_url::path_segment("issue key", key)?
            ))
        );
        // Widen the ms bounds by 1 ms on each side so Jira's strict vs
        // inclusive boundary checks cannot drop worklogs right on the boundary.
        let started_after = start_instant
            .as_millisecond()
            .checked_sub(1)
            .filter(|&ms| ms >= 0)
            .map(|ms| ms.to_string());
        let started_before = end_exclusive
            .as_millisecond()
            .checked_add(1)
            .filter(|&ms| ms >= 0)
            .map(|ms| ms.to_string());

        let mut all = Vec::new();
        let mut start_at: u32 = 0;

        loop {
            let max_results = WORKLOG_PAGE_SIZE.to_string();
            let start_at_text = start_at.to_string();
            let mut params: Vec<(&str, &str)> = vec![
                ("startAt", start_at_text.as_str()),
                ("maxResults", max_results.as_str()),
            ];
            if let Some(ref after) = started_after {
                params.push(("startedAfter", after.as_str()));
            }
            if let Some(ref before) = started_before {
                params.push(("startedBefore", before.as_str()));
            }
            let url = reqwest::Url::parse_with_params(&base_url, params)
                .context("Failed to build worklog listing URL")?;

            let response = self.get_json(url.as_str()).await?;
            let page: JiraWorklogResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse worklog response",
            )
            .await?;

            let page_count = u32::try_from(page.worklogs.len()).unwrap_or(u32::MAX);
            all.extend(page.worklogs);
            start_at = start_at.saturating_add(page_count);
            if page_count == 0 || start_at >= page.total {
                break;
            }
        }

        Ok(all)
    }
}

/// Builds a [`TargetUser::Single`] from the caller's `/myself` profile.
fn myself_target_user(myself: &MyselfProfile) -> Result<TargetUser> {
    let account_id = myself.account_id.trim();
    if account_id.is_empty() {
        bail!("Jira's /myself response did not include an accountId");
    }
    let display_name = myself.display_name.trim();
    Ok(TargetUser::Single(TimesheetUser {
        account_id: account_id.to_string(),
        display_name: (!display_name.is_empty()).then(|| display_name.to_string()),
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use jiff::civil::date;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::jira_deployment::ServerDcUnsupported;

    const ALICE_ID: &str = "123456:00000000-0000-0000-0000-00000000000a";
    const BOB_ID: &str = "123456:00000000-0000-0000-0000-00000000000b";

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    async fn mount_myself(server: &MockServer, account_id: &str, name: &str, tz: Option<&str>) {
        let mut body = json!({
            "accountId": account_id,
            "displayName": name,
        });
        if let Some(tz) = tz {
            body["timeZone"] = json!(tz);
        }
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mount_jql_ok(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(server)
            .await;
    }

    fn worklog_json(
        id: &str,
        author_name: &str,
        author_id: &str,
        time_spent: &str,
        seconds: u64,
        started: &str,
        comment: Option<&str>,
    ) -> serde_json::Value {
        let mut obj = json!({
            "id": id,
            "author": {
                "displayName": author_name,
                "accountId": author_id,
            },
            "timeSpent": time_spent,
            "timeSpentSeconds": seconds,
            "started": started,
        });
        if let Some(text) = comment {
            obj["comment"] = json!({
                "version": 1,
                "type": "doc",
                "content": [{
                    "type": "paragraph",
                    "content": [{"type": "text", "text": text}]
                }]
            });
        }
        obj
    }

    // ── Pure helpers ───────────────────────────────────────────────

    #[test]
    fn parse_timesheet_date_accepts_valid_and_rejects_invalid() {
        assert_eq!(parse_timesheet_date("2026-04-01"), Ok(date(2026, 4, 1)));
        assert_eq!(parse_timesheet_date(" 2026-12-31 "), Ok(date(2026, 12, 31)));
        for bad in ["", "2026-4-1", "2026-02-30", "2026/04/01", "yesterday"] {
            let err = parse_timesheet_date(bad).unwrap_err();
            assert!(err.contains("expected YYYY-MM-DD"), "{bad}: {err}");
        }
    }

    #[test]
    fn format_duration_handles_zero_and_combinations() {
        assert_eq!(format_duration(0), "0m");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(90), "1m 30s");
        assert_eq!(format_duration(3600), "1h");
        assert_eq!(format_duration(9000), "2h 30m");
        assert_eq!(format_duration(3661), "1h 1m 1s");
        assert_eq!(format_duration(3605), "1h 5s");
        assert_eq!(format_duration(144_000), "40h");
    }

    #[test]
    fn has_top_level_order_by_respects_quotes_parens_and_boundaries() {
        assert!(has_top_level_order_by(
            "project = ENG ORDER BY created DESC"
        ));
        assert!(has_top_level_order_by("order   by key asc"));
        assert!(has_top_level_order_by("status = Open\nORDER\tBY updated"));
        assert!(!has_top_level_order_by(
            "project = ENG AND labels = billable"
        ));
        assert!(!has_top_level_order_by(r#"summary ~ "order by date""#));
        assert!(!has_top_level_order_by("summary ~ 'ORDER BY priority'"));
        assert!(!has_top_level_order_by(
            r#"summary ~ "escaped \" ORDER BY""#
        ));
        assert!(!has_top_level_order_by("(project = ENG ORDER BY key)"));
        assert!(!has_top_level_order_by("ordered = true AND bypass = false"));
        assert!(!has_top_level_order_by("my_order by_date"));
        assert!(!has_top_level_order_by("order = 1"));
    }

    #[test]
    fn parse_worklog_started_instant_handles_jira_rfc3339_local_and_date() {
        let sydney = TimeZone::get("Australia/Sydney").unwrap();
        assert_eq!(
            parse_worklog_started_instant("2026-04-16T09:00:00.000+1000", &sydney),
            Some("2026-04-15T23:00:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_worklog_started_instant("2026-04-16T09:00:00Z", &sydney),
            Some("2026-04-16T09:00:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_worklog_started_instant("2026-04-16T09:00:00", &sydney),
            Some("2026-04-15T23:00:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_worklog_started_instant("2026-04-16", &sydney),
            Some("2026-04-15T14:00:00Z".parse().unwrap())
        );
        assert_eq!(parse_worklog_started_instant("not-a-date", &sydney), None);
    }

    #[test]
    fn build_timesheet_jql_widens_window_and_quotes_inputs() {
        let jql = build_timesheet_jql(
            date(2026, 4, 1),
            date(2026, 4, 7),
            Some(ALICE_ID),
            Some("ENG"),
            Some("labels = billable"),
        );
        assert_eq!(
            jql,
            format!(
                r#"worklogDate >= "2026-03-31" AND worklogDate <= "2026-04-08" AND worklogAuthor = "{ALICE_ID}" AND project = "ENG" AND (labels = billable)"#
            )
        );
        let all_jql = build_timesheet_jql(date(2026, 4, 1), date(2026, 4, 1), None, None, None);
        assert_eq!(
            all_jql,
            r#"worklogDate >= "2026-03-31" AND worklogDate <= "2026-04-02""#
        );
    }

    // ── Client & wiremock tests ────────────────────────────────────

    #[tokio::test]
    async fn server_dc_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = client
            .get_timesheet(&TimesheetQuery::new(date(2026, 4, 1)))
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<ServerDcUnsupported>().is_some(), "{err}");
    }

    #[tokio::test]
    async fn rejects_invalid_inputs_before_any_request() {
        let server = MockServer::start().await;
        let client = cloud_client(&server);

        let mut inverted = TimesheetQuery::new(date(2026, 4, 10));
        inverted.to = Some(date(2026, 4, 1));
        let err = client.get_timesheet(&inverted).await.unwrap_err();
        assert!(err.to_string().contains("is after end date"), "{err}");

        let mut blank_user = TimesheetQuery::new(date(2026, 4, 1));
        blank_user.user = Some("   ".into());
        assert!(client
            .get_timesheet(&blank_user)
            .await
            .unwrap_err()
            .to_string()
            .contains("user must not be blank"));

        let mut blank_project = TimesheetQuery::new(date(2026, 4, 1));
        blank_project.project = Some(" ".into());
        assert!(client
            .get_timesheet(&blank_project)
            .await
            .unwrap_err()
            .to_string()
            .contains("project must not be blank"));

        let mut blank_jql = TimesheetQuery::new(date(2026, 4, 1));
        blank_jql.jql = Some(String::new());
        assert!(client
            .get_timesheet(&blank_jql)
            .await
            .unwrap_err()
            .to_string()
            .contains("jql must not be blank"));

        let mut ordered = TimesheetQuery::new(date(2026, 4, 1));
        ordered.jql = Some("project = ENG ORDER BY created DESC".into());
        assert!(client
            .get_timesheet(&ordered)
            .await
            .unwrap_err()
            .to_string()
            .contains("without ORDER BY"));
    }

    #[tokio::test]
    async fn inline_worklogs_filter_by_author_and_date_range_and_aggregate() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice Example", Some("Australia/Sydney")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "key": "ENG-2",
                        "fields": {
                            "summary": "Fix auth",
                            "worklog": {
                                "total": 4,
                                "worklogs": [
                                    // Inside window (2026-04-02 in Sydney)
                                    worklog_json("201", "Alice Example", ALICE_ID, "2h", 7200, "2026-04-02T09:00:00.000+1100", Some("Fixed token refresh")),
                                    // Other author on same issue (JQL cross-product!) -> filtered out
                                    worklog_json("202", "Bob Builder", BOB_ID, "3h", 10800, "2026-04-02T10:00:00.000+1100", None),
                                    // Before window (2026-03-31 23:30 Sydney) -> filtered out
                                    worklog_json("203", "Alice Example", ALICE_ID, "1h", 3600, "2026-03-31T23:30:00.000+1100", None),
                                    // After window (2026-04-08 00:00 Sydney, UTC+10 after DST) -> filtered out
                                    worklog_json("204", "Alice Example", ALICE_ID, "1h", 3600, "2026-04-08T00:00:00.000+1000", None),
                                ]
                            }
                        }
                    },
                    {
                        "key": "ENG-1",
                        "fields": {
                            "summary": "Build API",
                            "worklog": {
                                "total": 2,
                                "worklogs": [
                                    // 2026-03-31T13:30:00Z is 2026-04-01T00:30:00+1100 in Sydney -> inside window on 2026-04-01!
                                    worklog_json("101", "Alice Example", ALICE_ID, "1h 30m", 5400, "2026-03-31T13:30:00.000+0000", Some("Early morning")),
                                    // Same day as ENG-2, later
                                    worklog_json("102", "Alice Example", ALICE_ID, "30m", 1800, "2026-04-02T14:00:00.000+1100", None),
                                ]
                            }
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut query = TimesheetQuery::new(date(2026, 4, 1));
        query.to = Some(date(2026, 4, 7));
        let sheet = client.get_timesheet(&query).await.unwrap();

        assert_eq!(sheet.from, "2026-04-01");
        assert_eq!(sheet.to, "2026-04-07");
        assert_eq!(sheet.time_zone, "Australia/Sydney");
        assert_eq!(
            sheet.user,
            Some(TimesheetUser {
                account_id: ALICE_ID.into(),
                display_name: Some("Alice Example".into()),
            })
        );
        assert_eq!(sheet.total_seconds, 14_400);
        assert_eq!(sheet.total_time_spent, "4h");
        assert_eq!(sheet.entry_count, 3);
        assert_eq!(sheet.issue_count, 2);
        assert_eq!(sheet.issues_scanned, 2);
        assert!(!sheet.has_more);

        // Chronological order: 101 (Apr 1 00:30), 201 (Apr 2 09:00), 102 (Apr 2 14:00)
        let ids: Vec<&str> = sheet
            .entries
            .iter()
            .map(|e| e.worklog_id.as_str())
            .collect();
        assert_eq!(ids, vec!["101", "201", "102"]);
        assert_eq!(sheet.entries[0].date, "2026-04-01");
        assert_eq!(sheet.entries[0].comment.as_deref(), Some("Early morning"));

        assert_eq!(sheet.by_issue.len(), 2);
        assert_eq!(sheet.by_issue[0].issue_key, "ENG-1");
        assert_eq!(sheet.by_issue[0].total_time_spent, "2h");
        assert_eq!(sheet.by_issue[0].entry_count, 2);
        assert_eq!(sheet.by_issue[1].issue_key, "ENG-2");
        assert_eq!(sheet.by_issue[1].total_time_spent, "2h");
        assert_eq!(sheet.by_issue[1].entry_count, 1);

        assert_eq!(sheet.by_date.len(), 2);
        assert_eq!(sheet.by_date[0].date, "2026-04-01");
        assert_eq!(sheet.by_date[0].total_time_spent, "1h 30m");
        assert_eq!(sheet.by_date[1].date, "2026-04-02");
        assert_eq!(sheet.by_date[1].total_time_spent, "2h 30m");

        assert_eq!(sheet.by_author.len(), 1);
        assert_eq!(sheet.by_author[0].author, "Alice Example");
        assert_eq!(sheet.by_author[0].total_time_spent, "4h");
    }

    #[tokio::test]
    async fn omitted_to_defaults_to_today_and_rejects_future_from() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": []})))
            .mount(&server)
            .await;

        let _clock = fix_now("2026-04-16T12:00:00Z".parse().unwrap());
        let client = cloud_client(&server);

        let sheet = client
            .get_timesheet(&TimesheetQuery::new(date(2026, 4, 10)))
            .await
            .unwrap();
        assert_eq!(sheet.from, "2026-04-10");
        assert_eq!(sheet.to, "2026-04-16");

        let future = client
            .get_timesheet(&TimesheetQuery::new(date(2026, 4, 20)))
            .await
            .unwrap_err();
        assert!(future.to_string().contains("is after today"), "{future}");
    }

    #[tokio::test]
    async fn missing_or_unknown_timezone_falls_back_to_utc() {
        // Missing timezone
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", None).await;
        mount_jql_ok(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": []})))
            .mount(&server)
            .await;
        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 1));
        assert_eq!(client.get_timesheet(&q).await.unwrap().time_zone, "UTC");

        // Unknown timezone emits warning and falls back to UTC
        let server2 = MockServer::start().await;
        mount_myself(&server2, ALICE_ID, "Alice", Some("Mars/Olympus_Mons")).await;
        mount_jql_ok(&server2).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": []})))
            .mount(&server2)
            .await;
        let client2 = cloud_client(&server2);
        let (sheet, warned) = warnings::collect(client2.get_timesheet(&q)).await;
        assert_eq!(sheet.unwrap().time_zone, "UTC");
        assert!(warned.iter().any(|w| w.contains("Mars/Olympus_Mons")));
    }

    #[tokio::test]
    async fn truncated_or_missing_inline_worklogs_paginate_per_issue_endpoint() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "key": "ENG-10",
                        "fields": {
                            "summary": "Truncated inline",
                            "worklog": {
                                "total": 2,
                                "worklogs": [
                                    worklog_json("1", "Alice", ALICE_ID, "1h", 3600, "2026-04-02T09:00:00.000+0000", None)
                                ]
                            }
                        }
                    },
                    {
                        "key": "ENG-11",
                        "fields": {
                            "summary": "Omitted inline"
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        // ENG-10 paginates over 2 pages
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-10/worklog"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 2,
                "worklogs": [
                    worklog_json("1", "Alice", ALICE_ID, "1h", 3600, "2026-04-02T09:00:00.000+0000", None)
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-10/worklog"))
            .and(query_param("startAt", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 2,
                "worklogs": [
                    worklog_json("2", "Alice", ALICE_ID, "30m", 1800, "2026-04-02T11:00:00.000+0000", None)
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        // ENG-11 returns one page with empty worklogs (e.g. none in window)
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-11/worklog"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 1,
                "worklogs": [
                    worklog_json("3", "Alice", ALICE_ID, "15m", 900, "2026-04-03T10:00:00.000+0000", None)
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        let sheet = client.get_timesheet(&q).await.unwrap();
        assert_eq!(sheet.entry_count, 3);
        assert_eq!(sheet.total_time_spent, "1h 45m");
    }

    #[tokio::test]
    async fn search_pagination_and_max_issues_truncation_set_has_more() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"maxResults": 1})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-1",
                    "fields": {
                        "summary": "First",
                        "worklog": {
                            "total": 1,
                            "worklogs": [
                                worklog_json("1", "Alice", ALICE_ID, "1h", 3600, "2026-04-02T09:00:00.000+0000", None)
                            ]
                        }
                    }
                }],
                "nextPageToken": "tok-2"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        q.max_issues = 1;
        let sheet = client.get_timesheet(&q).await.unwrap();
        assert_eq!(sheet.issues_scanned, 1);
        assert!(sheet.has_more);
        assert_eq!(sheet.entry_count, 1);
    }

    #[tokio::test]
    async fn unlimited_search_follows_next_page_token() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"nextPageToken": "page2"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-2",
                    "fields": {
                        "summary": "Second",
                        "worklog": {
                            "total": 1,
                            "worklogs": [
                                worklog_json("2", "Alice", ALICE_ID, "1h", 3600, "2026-04-02T10:00:00.000+0000", None)
                            ]
                        }
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-1",
                    "fields": {
                        "summary": "First",
                        "worklog": {
                            "total": 1,
                            "worklogs": [
                                worklog_json("1", "Alice", ALICE_ID, "1h", 3600, "2026-04-02T09:00:00.000+0000", None)
                            ]
                        }
                    }
                }],
                "nextPageToken": "page2"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        q.max_issues = 0;
        let sheet = client.get_timesheet(&q).await.unwrap();
        assert_eq!(sheet.issues_scanned, 2);
        assert!(!sheet.has_more);
        assert_eq!(sheet.total_time_spent, "2h");
    }

    #[tokio::test]
    async fn user_modes_all_me_account_id_name_and_errors() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice Example", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-1",
                    "fields": {
                        "summary": "Shared",
                        "worklog": {
                            "total": 2,
                            "worklogs": [
                                worklog_json("1", "Alice Example", ALICE_ID, "1h", 3600, "2026-04-02T09:00:00.000+0000", None),
                                worklog_json("2", "Bob Builder", BOB_ID, "2h", 7200, "2026-04-02T10:00:00.000+0000", None),
                            ]
                        }
                    }
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .and(query_param("query", "bob@example.com"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"accountId": BOB_ID, "displayName": "Bob Builder", "emailAddress": "bob@example.com", "active": false}
            ])))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .and(query_param("query", "Ghost"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .and(query_param("query", "Dup"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"accountId": ALICE_ID, "displayName": "Dup", "emailAddress": "a@example.com", "active": true},
                {"accountId": BOB_ID, "displayName": "Dup", "active": false}
            ])))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let base = |user: Option<&str>| TimesheetQuery {
            from: date(2026, 4, 1),
            to: Some(date(2026, 4, 7)),
            user: user.map(String::from),
            project: None,
            jql: None,
            max_issues: DEFAULT_TIMESHEET_MAX_ISSUES,
        };

        // `all` includes both authors
        let all = client.get_timesheet(&base(Some("ALL"))).await.unwrap();
        assert!(all.user.is_none());
        assert_eq!(all.entry_count, 2);
        assert_eq!(all.by_author.len(), 2);
        assert_eq!(all.total_time_spent, "3h");

        // `me` explicitly
        let me = client.get_timesheet(&base(Some("me"))).await.unwrap();
        assert_eq!(me.entry_count, 1);
        assert_eq!(me.total_time_spent, "1h");

        // Raw account ID
        let by_id = client.get_timesheet(&base(Some(BOB_ID))).await.unwrap();
        assert_eq!(
            by_id.user,
            Some(TimesheetUser {
                account_id: BOB_ID.into(),
                display_name: None,
            })
        );
        assert_eq!(by_id.entry_count, 1);
        assert_eq!(by_id.total_time_spent, "2h");

        // Inactive user by email
        let by_email = client
            .get_timesheet(&base(Some("bob@example.com")))
            .await
            .unwrap();
        assert_eq!(
            by_email.user,
            Some(TimesheetUser {
                account_id: BOB_ID.into(),
                display_name: Some("Bob Builder".into()),
            })
        );
        assert_eq!(by_email.entry_count, 1);

        // No match
        let err = client
            .get_timesheet(&base(Some("Ghost")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matched no Jira user"), "{err}");

        // Ambiguous match lists candidates + inactive tag
        let err = client.get_timesheet(&base(Some("Dup"))).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("matched 2 Jira users"), "{msg}");
        assert!(msg.contains("<a@example.com>"), "{msg}");
        assert!(msg.contains("[inactive]"), "{msg}");
    }

    #[tokio::test]
    async fn skips_missing_or_unparseable_started_with_warnings_and_rejects_empty_myself_id() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-1",
                    "fields": {
                        "summary": "Edge worklogs",
                        "worklog": {
                            "total": 2,
                            "worklogs": [
                                {
                                    "id": "1",
                                    "author": {"displayName": "Alice", "accountId": ALICE_ID},
                                    "timeSpent": "1h",
                                    "timeSpentSeconds": 3600
                                },
                                {
                                    "id": "2",
                                    "author": {"displayName": "Alice", "accountId": ALICE_ID},
                                    "timeSpent": "1h",
                                    "timeSpentSeconds": 3600,
                                    "started": "bogus"
                                }
                            ]
                        }
                    }
                }]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        let (res, warned) = warnings::collect(client.get_timesheet(&q)).await;
        let sheet = res.unwrap();
        assert_eq!(sheet.entry_count, 0);
        assert!(warned.iter().any(|w| w.contains("has no start time")));
        assert!(warned.iter().any(|w| w.contains("unparseable start time")));

        // Empty accountId from /myself
        let server2 = MockServer::start().await;
        mount_myself(&server2, "", "", Some("UTC")).await;
        let client2 = cloud_client(&server2);
        let err = client2.get_timesheet(&q).await.unwrap_err();
        assert!(
            err.to_string().contains("did not include an accountId"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn jql_validation_error_stops_before_search() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "bad", "errors": ["The value 'NOPE' does not exist for the field 'project'."]}]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        q.project = Some("NOPE".into());
        let err = client.get_timesheet(&q).await.unwrap_err();
        assert!(err.to_string().contains("Jira rejected the JQL query"));
    }

    #[tokio::test]
    async fn worklog_pagination_stops_on_empty_page() {
        let server = MockServer::start().await;
        mount_myself(&server, ALICE_ID, "Alice", Some("UTC")).await;
        mount_jql_ok(&server).await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "ENG-99",
                    "fields": {"summary": "Empty page"}
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/ENG-99/worklog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total": 5,
                "worklogs": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let mut q = TimesheetQuery::new(date(2026, 4, 1));
        q.to = Some(date(2026, 4, 7));
        let sheet = client.get_timesheet(&q).await.unwrap();
        assert_eq!(sheet.entry_count, 0);
    }
}
