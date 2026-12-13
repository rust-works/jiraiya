//! A report of a sprint's outcome: what was committed at its start, what was
//! completed, added and removed, what was carried over, and the estimates
//! behind each (rust-works/jiraiya#450).
//!
//! Jira publishes no report endpoint, so the report is rebuilt from documented
//! reads, changing nothing:
//!
//! 1. The sprint, the configuration and projects of the board it was created
//!    on (its done column and estimation field) and the site's Sprint field.
//! 2. The candidate issues, by JQL search: those in the sprint now, and those
//!    of the board's projects updated since it started, since an issue removed
//!    from the sprint was updated by the removal and is no longer in it.
//! 3. The candidates' changes of the Sprint field
//!    (`changelog/bulkfetch`), which say which of them were ever in it.
//! 4. Those issues' current fields (`issue/bulkfetch`) and their changes of
//!    status and estimate, so that each is read as it was at the sprint's
//!    start and end rather than as it is now.
//!
//! What cannot be known this way is said in the report itself
//! ([`SprintReport::limitations`]), and a report that is known to be short of
//! something says that first ([`SprintReport::complete`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{anyhow, bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::SPRINT_CUSTOM_TYPE;
use crate::atlassian::jira_bulk_read::{BulkOutcome, FieldChange};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{AgileSprint, JiraIssueEnvelope};
use crate::atlassian::query_literal::jql_literal;
use crate::atlassian::search::parse_timestamp;
use crate::utils::time::rfc3339_secs;

/// Feature label used when refusing Jira Server/Data Center PAT clients.
const FEATURE: &str = "The Jira sprint report";

/// How many recently updated issues are searched for removed ones unless the
/// caller says otherwise.
pub const DEFAULT_SCAN_LIMIT: u32 = 10_000;

/// Issues asked for per `search/jql` page; Jira's most when only IDs and a
/// few fields are asked for.
const SEARCH_PAGE_SIZE: u32 = 5000;

/// How many days before the sprint's start the search for removed issues
/// reaches back, so that the user's time zone, in which Jira reads a JQL
/// date, cannot cut off a change made just after the start.
const SCAN_MARGIN_DAYS: i64 = 2;

/// What the report cannot know, whatever the sprint.
const LIMITATIONS: [&str; 6] = [
    "Deleted issues, archived issues and issues you cannot see are not in it.",
    "An issue removed from the sprint is found only in the projects searched; one moved to \
     another project since then is missed unless that project is named too.",
    "The start is the sprint's start date, which can be edited; Jira's own report may use the \
     moment the sprint was started, which the API does not give.",
    "The done column and the estimation field are the board's as configured now.",
    "The search index lags, so a change made in the last moments may be missing.",
    "Sub-tasks are listed but not counted.",
];

/// What a report is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SprintReportOptions {
    /// Projects searched for removed issues besides the board's and those of
    /// the sprint's issues.
    pub projects: Vec<String>,
    /// The estimation field, by ID or name, in place of the board's.
    pub points_field: Option<String>,
    /// How many recently updated issues are searched for removed ones, `0`
    /// for all of them.
    pub scan_limit: u32,
}

impl Default for SprintReportOptions {
    fn default() -> Self {
        Self {
            projects: Vec::new(),
            points_field: None,
            scan_limit: DEFAULT_SCAN_LIMIT,
        }
    }
}

/// The report of one sprint.
#[derive(Debug, Clone, Serialize)]
pub struct SprintReport {
    /// `false` when something is known to be missing or unreliable, as
    /// `incomplete_reasons` says. First, so that a reply cut short still says
    /// so. `true` does not lift the standing `limitations`.
    pub complete: bool,
    /// Why the report is incomplete.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete_reasons: Vec<String>,
    /// Where the figures may differ from what a reader would expect.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The sprint.
    pub sprint: AgileSprint,
    /// The board whose done column and estimation field were used.
    pub board_id: u64,
    /// The moment "committed" is read at: the sprint's start date.
    pub start: String,
    /// The moment the outcome is read at: when a closed sprint was completed,
    /// and now for an active one.
    pub end: String,
    /// The estimation field, absent when the board does not estimate with one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate: Option<EstimateField>,
    /// Names of the statuses in the board's done column, which make an issue
    /// completed.
    pub done_statuses: Vec<String>,
    /// What was searched.
    pub scanned: Scanned,
    /// What the report cannot know. Before the lists, as `scanned` is, so
    /// that a reply cut short keeps both.
    pub limitations: Vec<String>,
    /// Sub-tasks in the sprint, which no figure counts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subtasks_not_counted: Vec<String>,
    /// The figures.
    pub summary: SprintSummary,
    /// Every issue that was in the sprint at some time between `start` and
    /// `end`, sub-tasks apart.
    pub issues: Vec<SprintReportIssue>,
}

/// The field estimates are read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EstimateField {
    /// Field ID.
    pub field_id: String,
    /// Field name.
    pub name: String,
    /// `seconds` for a time estimate, otherwise `points`.
    pub unit: &'static str,
}

/// What was searched for the sprint's issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Scanned {
    /// The projects searched for issues removed from the sprint.
    pub projects: Vec<String>,
    /// The date from which their updated issues were searched.
    pub updated_since: String,
    /// How many candidate issues had their Sprint history read.
    pub issues: usize,
}

/// A number of issues and the sum of their estimates.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Bucket {
    /// How many issues.
    pub issues: usize,
    /// The sum of their estimates, absent when the board does not estimate
    /// with a field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<f64>,
    /// How many of them had no estimate.
    #[serde(skip_serializing_if = "is_zero")]
    pub unestimated: usize,
    /// Their keys.
    pub keys: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The sprint's figures. Each estimate is the one at the moment the bucket
/// names.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SprintSummary {
    /// In the sprint at its start and not done then, estimated as at the
    /// start.
    pub committed: Bucket,
    /// Those of `committed` that were completed, estimated as at the end.
    pub committed_completed: Bucket,
    /// In the sprint at its start and already done then, estimated as at the
    /// start. Not committed, as in Jira's own report.
    pub done_before_start: Bucket,
    /// Not in the sprint at its start and added after it, estimated as when
    /// added. Includes those removed again.
    pub added: Bucket,
    /// Taken out after the start and not back by the end, estimated as when
    /// removed.
    pub removed: Bucket,
    /// Completed in the sprint: in it at the end, in a done status then, and
    /// not already done when they entered it.
    pub completed: Bucket,
    /// In the sprint at the end, and done since before they entered it.
    pub completed_outside_sprint: Bucket,
    /// In the sprint at the end and not done: carried over, when the sprint
    /// is closed.
    pub not_completed: Bucket,
    /// Issues of the report that had been in an earlier sprint.
    pub carried_in: Bucket,
    /// In the sprint at the end.
    pub final_scope: Bucket,
    /// The part of the difference between `committed` and `final_scope` that
    /// is changed estimates: `final_scope - committed - done_before_start -
    /// added + removed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_change: Option<f64>,
    /// `final_scope` by the category of each issue's status at the end.
    pub by_status_category: ByStatusCategory,
}

/// Issues and estimates by status category.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ByStatusCategory {
    /// Category `new`.
    pub to_do: Bucket,
    /// Category `indeterminate`.
    pub in_progress: Bucket,
    /// Category `done`.
    pub done: Bucket,
    /// A status whose category Jira's status list does not give.
    #[serde(skip_serializing_if = "bucket_is_empty")]
    pub unknown: Bucket,
}

fn bucket_is_empty(bucket: &Bucket) -> bool {
    bucket.issues == 0
}

/// What became of an issue in the sprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SprintOutcome {
    /// Done at the end, having been finished in the sprint.
    Completed,
    /// Done at the end, and done since before it entered the sprint.
    CompletedOutsideSprint,
    /// In the sprint at the end and not done.
    NotCompleted,
    /// Taken out of the sprint before the end.
    Removed,
}

impl SprintOutcome {
    /// The outcome's name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::CompletedOutsideSprint => "completed_outside_sprint",
            Self::NotCompleted => "not_completed",
            Self::Removed => "removed",
        }
    }
}

/// Another sprint an issue is or was in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OtherSprint {
    /// Sprint ID.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its state now.
    pub state: String,
}

/// One issue of the sprint.
#[derive(Debug, Clone, Serialize)]
pub struct SprintReportIssue {
    /// Issue key, as it is now.
    pub key: String,
    /// Summary, as it is now.
    pub summary: String,
    /// Issue type, as it is now.
    pub issue_type: String,
    /// What became of it.
    pub outcome: SprintOutcome,
    /// Whether it was in the sprint at the start and not done then.
    pub committed: bool,
    /// Whether it was in the sprint at the start and already done then.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub done_before_start: bool,
    /// When it was added, if it was not in the sprint at the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    /// When it was removed, if its outcome is `removed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<String>,
    /// Its status at the end, or when removed.
    pub status: String,
    /// That status's category key (`new`, `indeterminate` or `done`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_category: Option<String>,
    /// Its estimate at the start, or when added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_at_entry: Option<f64>,
    /// Its estimate at the end, or when removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate: Option<f64>,
    /// Sprints completed before this one started that it was in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub earlier_sprints: Vec<OtherSprint>,
    /// The other sprints it is in now, besides the earlier ones: where a
    /// carried-over or removed issue went. None means the backlog.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub later_sprints: Vec<OtherSprint>,
}

// ── what was read ──────────────────────────────────────────────────────────

/// One candidate issue that is or was in the sprint, as read.
#[derive(Debug, Clone)]
struct Subject {
    key: String,
    summary: String,
    issue_type: String,
    created: Timestamp,
    status_id: String,
    status_name: String,
    estimate: Option<f64>,
    sprints: Vec<SprintRef>,
    /// Changes of the Sprint, status and estimate fields, oldest first.
    changes: Vec<FieldChange>,
}

/// An entry of the Sprint field's current value.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SprintRef {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    complete_date: Option<String>,
}

/// What the figures are computed from, besides the issues.
struct Frame<'a> {
    sprint_id: u64,
    start: Timestamp,
    end: Timestamp,
    sprint_field: &'a str,
    estimate_field: Option<&'a str>,
    done: &'a HashSet<String>,
    /// Status ID to category key.
    categories: &'a HashMap<String, String>,
}

// ── history ────────────────────────────────────────────────────────────────

/// Whether the Sprint field value `value` (IDs separated by commas) holds
/// sprint `id`.
fn holds(value: Option<&str>, id: u64) -> bool {
    value.is_some_and(|value| {
        value
            .split(',')
            .any(|part| part.trim().parse::<u64>() == Ok(id))
    })
}

/// When an issue was in the sprint: its membership at creation, and each time
/// that changed after.
struct Membership {
    created: Timestamp,
    initial: bool,
    /// The new membership at each change of it, oldest first.
    flips: Vec<(Timestamp, bool)>,
}

impl Membership {
    fn of(subject: &Subject, frame: &Frame<'_>) -> Self {
        let now = subject.sprints.iter().any(|s| s.id == frame.sprint_id);
        let mut changes = subject
            .changes
            .iter()
            .filter(|c| c.field_id == frame.sprint_field)
            .peekable();
        let initial = changes
            .peek()
            .map_or(now, |first| holds(first.from.as_deref(), frame.sprint_id));
        let mut member = initial;
        let mut flips = Vec::new();
        for change in changes {
            let to = holds(change.to.as_deref(), frame.sprint_id);
            if to != member {
                member = to;
                flips.push((change.at, to));
            }
        }
        Self {
            created: subject.created,
            initial,
            flips,
        }
    }

    /// Whether the history ends where the field is now.
    fn last(&self) -> bool {
        self.flips.last().map_or(self.initial, |&(_, to)| to)
    }

    fn at(&self, at: Timestamp) -> bool {
        at >= self.created
            && self
                .flips
                .iter()
                .take_while(|&&(when, _)| when <= at)
                .last()
                .map_or(self.initial, |&(_, to)| to)
    }

    /// When it first entered the sprint after `start` and no later than
    /// `end`.
    fn first_entry(&self, start: Timestamp, end: Timestamp) -> Option<Timestamp> {
        let created_in =
            (self.initial && self.created > start && self.created <= end).then_some(self.created);
        created_in.or_else(|| {
            self.flips
                .iter()
                .find(|&&(when, to)| to && when > start && when <= end)
                .map(|&(when, _)| when)
        })
    }

    /// When it last left the sprint after `start` and no later than `end`.
    fn last_exit(&self, start: Timestamp, end: Timestamp) -> Option<Timestamp> {
        self.flips
            .iter()
            .rev()
            .find(|&&(when, to)| !to && when > start && when <= end)
            .map(|&(when, _)| when)
    }
}

/// The last change of `field` at or before `at`, or failing that the first
/// after it, whose `from` then holds the value at `at`.
fn around<'a>(
    changes: &'a [FieldChange],
    field: &str,
    at: Timestamp,
) -> (Option<&'a FieldChange>, Option<&'a FieldChange>) {
    let mut of_field = changes.iter().filter(|c| c.field_id == field);
    let mut before = None;
    for change in of_field.by_ref() {
        if change.at > at {
            return (before, Some(change));
        }
        before = Some(change);
    }
    (before, None)
}

/// The status ID and name of an issue at `at`.
fn status_at(subject: &Subject, at: Timestamp) -> (String, String) {
    let (before, after) = around(&subject.changes, "status", at);
    let (id, name) = match (before, after) {
        (Some(change), _) => (change.to.clone(), change.to_string.clone()),
        (None, Some(change)) => (change.from.clone(), change.from_string.clone()),
        (None, None) => (
            Some(subject.status_id.clone()),
            Some(subject.status_name.clone()),
        ),
    };
    (id.unwrap_or_default(), name.unwrap_or_default())
}

/// The estimate of an issue at `at`. `Err` holds a value that is not a number.
fn estimate_at(subject: &Subject, field: &str, at: Timestamp) -> Result<Option<f64>, String> {
    let (before, after) = around(&subject.changes, field, at);
    let text = match (before, after) {
        (Some(change), _) => change.to_string.as_ref().or(change.to.as_ref()),
        (None, Some(change)) => change.from_string.as_ref().or(change.from.as_ref()),
        (None, None) => return Ok(subject.estimate),
    };
    match text.map(|t| t.trim()).filter(|t| !t.is_empty()) {
        None => Ok(None),
        Some(text) => text.parse().map(Some).map_err(|_| text.to_string()),
    }
}

// ── computing ──────────────────────────────────────────────────────────────

/// The issues of the report, and what could not be made of the histories.
#[derive(Debug, Default)]
struct Computed {
    issues: Vec<SprintReportIssue>,
    incomplete: Vec<String>,
    warnings: Vec<String>,
}

/// Reads each subject as it was between the frame's start and end. One that
/// was not in the sprint then is left out.
fn compute(subjects: &[Subject], frame: &Frame<'_>) -> Computed {
    let mut out = Computed::default();
    let mut unreadable = BTreeSet::new();
    let mut odd_history = BTreeSet::new();
    let mut unmapped = BTreeSet::new();
    let mut completed_late = BTreeMap::new();
    for subject in subjects {
        let membership = Membership::of(subject, frame);
        let holds_now = subject.sprints.iter().any(|s| s.id == frame.sprint_id);
        if membership.last() != holds_now {
            odd_history.insert(subject.key.clone());
        }
        let in_at_start = membership.at(frame.start);
        let added_at = if in_at_start {
            None
        } else {
            membership.first_entry(frame.start, frame.end)
        };
        if !in_at_start && added_at.is_none() {
            continue;
        }
        let done_before_start =
            in_at_start && frame.done.contains(&status_at(subject, frame.start).0);
        let entry = added_at.unwrap_or(frame.start);
        let member_at_end = membership.at(frame.end);
        let removed_at = (!member_at_end)
            .then(|| membership.last_exit(frame.start, frame.end))
            .flatten();
        let until = removed_at.unwrap_or(frame.end);
        let (status_id, status) = status_at(subject, until);
        let done = frame.done.contains(&status_id);
        let outcome = if !member_at_end {
            SprintOutcome::Removed
        } else if !done {
            SprintOutcome::NotCompleted
        } else if done_since_before(subject, frame, entry, until) {
            SprintOutcome::CompletedOutsideSprint
        } else {
            SprintOutcome::Completed
        };
        let status_category = frame.categories.get(&status_id).cloned();
        if status_category.as_deref() == Some("done") && !done {
            unmapped.insert(status.clone());
        }
        let mut estimate = |at| {
            let field = frame.estimate_field?;
            estimate_at(subject, field, at).unwrap_or_else(|_| {
                unreadable.insert(subject.key.clone());
                None
            })
        };
        let estimate_at_entry = estimate(entry);
        let estimate = estimate(until);
        // A sprint the issue was already in when it entered this one came
        // before it, even one completed after a start date set too early.
        let held = sprints_at(subject, frame, entry);
        let (earlier, later): (Vec<_>, Vec<_>) = subject
            .sprints
            .iter()
            .filter(|s| s.id != frame.sprint_id)
            .partition(|s| {
                if s.state != "closed" {
                    return false;
                }
                let completed = s.complete_date.as_deref().and_then(parse_timestamp);
                if completed.is_some_and(|completed| completed <= frame.start) {
                    return true;
                }
                // One completed after this sprint ended did not come before it.
                if completed.is_some_and(|completed| completed > frame.end) {
                    return false;
                }
                let carried = holds(Some(&held), s.id);
                if carried && completed.is_some() {
                    completed_late.insert(s.id, s.name.clone());
                }
                carried
            });
        let other = |s: &SprintRef| OtherSprint {
            id: s.id,
            name: s.name.clone(),
            state: s.state.clone(),
        };
        out.issues.push(SprintReportIssue {
            key: subject.key.clone(),
            summary: subject.summary.clone(),
            issue_type: subject.issue_type.clone(),
            outcome,
            committed: in_at_start && !done_before_start,
            done_before_start,
            added_at: added_at.map(rfc3339_secs),
            removed_at: removed_at.map(rfc3339_secs),
            status,
            status_category,
            estimate_at_entry,
            estimate,
            earlier_sprints: earlier.into_iter().map(other).collect(),
            later_sprints: later.into_iter().map(other).collect(),
        });
    }
    out.issues.sort_by_key(|i| key_order(&i.key));
    if !odd_history.is_empty() {
        out.incomplete.push(format!(
            "The Sprint history of {} does not end at its current Sprint field (a change may \
             have been made while reading), so whether it was added or removed is unreliable",
            join(&odd_history)
        ));
    }
    if !unreadable.is_empty() {
        out.incomplete.push(format!(
            "An estimate in the history of {} is not a number, so the sums leave it out",
            join(&unreadable)
        ));
    }
    if !unmapped.is_empty() {
        out.warnings.push(format!(
            "Counted as not completed though the status category is done, because the board's \
             done column does not hold the status: {}",
            join(&unmapped)
        ));
    }
    if !completed_late.is_empty() {
        let names: Vec<String> = completed_late
            .iter()
            .map(|(id, name)| format!("{id} ({name})"))
            .collect();
        out.warnings.push(format!(
            "This sprint's start date is earlier than the completion of sprint {}, so it began \
             later than that date says: issues carried over from there may read as added after \
             the start rather than committed",
            names.join(", ")
        ));
    }
    out
}

/// The Sprint field's value (IDs separated by commas) of an issue at `at`: as
/// its history gives it, or what it holds now when it has not changed.
fn sprints_at(subject: &Subject, frame: &Frame<'_>, at: Timestamp) -> String {
    match around(&subject.changes, frame.sprint_field, at) {
        (Some(change), _) => change.to.clone().unwrap_or_default(),
        (None, Some(change)) => change.from.clone().unwrap_or_default(),
        (None, None) => subject
            .sprints
            .iter()
            .map(|s| s.id.to_string())
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// Whether an issue that is done at `until` was already done when it entered
/// the sprint at `entry`, and stayed so.
fn done_since_before(
    subject: &Subject,
    frame: &Frame<'_>,
    entry: Timestamp,
    until: Timestamp,
) -> bool {
    frame.done.contains(&status_at(subject, entry).0)
        && subject
            .changes
            .iter()
            .filter(|c| c.field_id == "status" && c.at > entry && c.at <= until)
            .all(|c| c.to.as_deref().is_some_and(|to| frame.done.contains(to)))
}

fn join(set: &BTreeSet<String>) -> String {
    set.iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Orders keys by project, then number.
fn key_order(key: &str) -> (String, u64) {
    let (project, number) = key.rsplit_once('-').unwrap_or((key, ""));
    (project.to_string(), number.parse().unwrap_or(u64::MAX))
}

/// The sum of `of` over the issues `keep` selects.
fn bucket(
    issues: &[SprintReportIssue],
    estimated: bool,
    keep: impl Fn(&SprintReportIssue) -> bool,
    of: impl Fn(&SprintReportIssue) -> Option<f64>,
) -> Bucket {
    let mut bucket = Bucket {
        points: estimated.then_some(0.0),
        ..Bucket::default()
    };
    for issue in issues.iter().filter(|i| keep(i)) {
        bucket.issues += 1;
        bucket.keys.push(issue.key.clone());
        if let Some(points) = &mut bucket.points {
            match of(issue) {
                Some(estimate) => *points += estimate,
                None => bucket.unestimated += 1,
            }
        }
    }
    bucket.points = bucket.points.map(rounded);
    bucket
}

/// `sum` without the noise adding binary fractions leaves (0.1 + 0.2).
fn rounded(sum: f64) -> f64 {
    (sum * 1e6).round() / 1e6
}

fn summarize(issues: &[SprintReportIssue], estimated: bool) -> SprintSummary {
    use SprintOutcome::{Completed, CompletedOutsideSprint, NotCompleted, Removed};
    let at_end = |i: &SprintReportIssue| i.estimate;
    let at_entry = |i: &SprintReportIssue| i.estimate_at_entry;
    let count = |keep: &dyn Fn(&SprintReportIssue) -> bool,
                 of: &dyn Fn(&SprintReportIssue) -> Option<f64>| {
        bucket(issues, estimated, keep, of)
    };
    let category = |key: &str| {
        count(
            &|i| i.outcome != Removed && i.status_category.as_deref() == Some(key),
            &at_end,
        )
    };
    let committed = count(&|i| i.committed, &at_entry);
    let done_before_start = count(&|i| i.done_before_start, &at_entry);
    let added = count(&|i| i.added_at.is_some(), &at_entry);
    let removed = count(&|i| i.outcome == Removed, &at_end);
    let final_scope = count(&|i| i.outcome != Removed, &at_end);
    let estimate_change = estimated.then(|| {
        let sum = |b: &Bucket| b.points.unwrap_or_default();
        rounded(
            sum(&final_scope) - sum(&committed) - sum(&done_before_start) - sum(&added)
                + sum(&removed),
        )
    });
    SprintSummary {
        committed_completed: count(&|i| i.committed && i.outcome == Completed, &at_end),
        completed: count(&|i| i.outcome == Completed, &at_end),
        completed_outside_sprint: count(&|i| i.outcome == CompletedOutsideSprint, &at_end),
        not_completed: count(&|i| i.outcome == NotCompleted, &at_end),
        carried_in: count(&|i| !i.earlier_sprints.is_empty(), &at_end),
        by_status_category: ByStatusCategory {
            to_do: category("new"),
            in_progress: category("indeterminate"),
            done: category("done"),
            unknown: count(
                &|i| {
                    i.outcome != Removed
                        && !matches!(
                            i.status_category.as_deref(),
                            Some("new" | "indeterminate" | "done")
                        )
                },
                &at_end,
            ),
        },
        committed,
        done_before_start,
        added,
        removed,
        final_scope,
        estimate_change,
    }
}

// ── reading ────────────────────────────────────────────────────────────────

/// An issue a search found.
#[derive(Deserialize)]
struct Found {
    id: String,
    #[serde(default)]
    fields: FoundFields,
}

#[derive(Default, Deserialize)]
struct FoundFields {
    #[serde(default)]
    project: Option<FoundProject>,
}

#[derive(Deserialize)]
struct FoundProject {
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoundPage {
    #[serde(default)]
    issues: Vec<Found>,
    #[serde(default)]
    next_page_token: Option<String>,
}

impl Subject {
    fn read(
        issue: &JiraIssueEnvelope,
        sprint_field: &str,
        estimate_field: Option<&str>,
    ) -> Result<(Self, bool)> {
        let field = |name: &str| issue.fields.get(name).unwrap_or(&Value::Null);
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let status = field("status");
        let created = field("created")
            .as_str()
            .and_then(parse_timestamp)
            .ok_or_else(|| anyhow!("Jira gave no creation time for {}", issue.key))?;
        let sprints = match field(sprint_field) {
            Value::Null => Vec::new(),
            value => serde_json::from_value(value.clone())
                .with_context(|| format!("Failed to parse the Sprint field of {}", issue.key))?,
        };
        let issue_type = field("issuetype");
        let subject = Self {
            key: issue.key.clone(),
            summary: text(field("summary")),
            issue_type: text(&issue_type["name"]),
            created,
            status_id: text(&status["id"]),
            status_name: text(&status["name"]),
            estimate: estimate_field.and_then(|id| field(id).as_f64()),
            sprints,
            changes: Vec::new(),
        };
        Ok((subject, issue_type["subtask"].as_bool().unwrap_or(false)))
    }
}

impl AtlassianClient {
    /// Builds the report of sprint `sprint_id`. Reads only.
    ///
    /// # Errors
    ///
    /// Under a personal access token, before anything is sent; when the
    /// sprint has not started or no board can be told for it; and when a
    /// request fails.
    pub async fn sprint_report(
        &self,
        sprint_id: u64,
        options: &SprintReportOptions,
    ) -> Result<SprintReport> {
        self.require_jira_cloud(FEATURE, ServerDcGap::CloudOnly)?;
        let points_field = options.points_field.as_deref().map(str::trim);
        if points_field == Some("") {
            bail!("The points field is blank: name a field, or leave it out to use the board's");
        }
        let now = Timestamp::now();
        let sprint = self.get_sprint(sprint_id).await?;
        if sprint.state == "future" {
            bail!(
                "Sprint {sprint_id} ({}) has not started, so there is nothing to report",
                sprint.name
            );
        }
        let date = |value: Option<&String>, what: &str| {
            value
                .and_then(|v| parse_timestamp(v))
                .ok_or_else(|| anyhow!("Jira gives sprint {sprint_id} no readable {what}"))
        };
        let start = date(sprint.start_date.as_ref(), "start date")?;
        // An active sprint's outcome is everything that has happened, however
        // this machine's clock compares with the site's.
        let (end, read_to) = if sprint.state == "closed" {
            let completed = date(sprint.complete_date.as_ref(), "completion date")?;
            (completed, completed)
        } else {
            (now, Timestamp::MAX)
        };
        let board_id = sprint.origin_board_id.ok_or_else(|| {
            anyhow!(
                "Jira does not say which board sprint {sprint_id} belongs to, so its done column \
                 cannot be told"
            )
        })?;

        let config = self.get_board_configuration(board_id).await?;
        let done_column = config
            .columns
            .iter()
            .rev()
            .find(|column| !column.statuses.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "Board {board_id} has no column with statuses, so which issues are done \
                     cannot be told"
                )
            })?;
        let done: HashSet<String> = done_column.statuses.iter().map(|s| s.id.clone()).collect();
        let done_statuses: Vec<String> = done_column
            .statuses
            .iter()
            .map(|s| s.name.clone().unwrap_or_else(|| s.id.clone()))
            .collect();
        let categories: HashMap<String, String> = self
            .status_lookup()
            .await?
            .into_iter()
            .filter_map(|(id, (_, category))| Some((id, category?)))
            .collect();

        let fields = self.get_fields().await?;
        let sprint_field = fields
            .iter()
            .find(|f| f.schema_custom.as_deref() == Some(SPRINT_CUSTOM_TYPE))
            .map(|f| f.id.clone())
            .ok_or_else(|| anyhow!("The site has no Sprint field that you can see"))?;
        let board_field = config
            .estimation
            .as_ref()
            .filter(|e| e.estimation_type == "field")
            .and_then(|e| e.field_id.clone());
        let estimate_field = match points_field {
            Some(named) => {
                // An ID is taken as written, so it may name no field, which
                // would read as a board on which nothing is estimated.
                let id = self.resolve_field_ids(&[named.to_string()]).await?.pop();
                match id.filter(|id| fields.iter().any(|f| f.id == *id)) {
                    Some(id) => Some(id),
                    None => bail!(
                        "Unknown points field `{named}`: the site has no such field that you \
                         can see (see `jiraiya jira field list`, MCP: `jira_field_list`)"
                    ),
                }
            }
            None => board_field,
        };
        let estimate = estimate_field.as_ref().map(|id| EstimateField {
            field_id: id.clone(),
            name: fields
                .iter()
                .find(|f| f.id == *id)
                .map_or_else(|| id.clone(), |f| f.name.clone()),
            unit: if id == "timeoriginalestimate" || id == "timeestimate" {
                "seconds"
            } else {
                "points"
            },
        });

        let mut incomplete = Vec::new();
        if end < start {
            incomplete.push(
                "The sprint's start date is after its end, so what was committed and what was \
                 added cannot be told apart"
                    .to_string(),
            );
        }

        // The issues in the sprint now.
        let project_field = ["project"];
        let (members, _) = self
            .search_found(&format!("sprint = {sprint_id}"), 0, &project_field)
            .await?;
        // Where an issue no longer in it may be.
        let mut projects: BTreeSet<String> = self
            .get_board_projects(board_id, 0)
            .await?
            .projects
            .into_iter()
            .map(|p| p.key)
            .collect();
        projects.extend(
            members
                .iter()
                .filter_map(|i| i.fields.project.as_ref().map(|p| p.key.clone())),
        );
        projects.extend(
            options
                .projects
                .iter()
                .map(|p| p.trim().to_ascii_uppercase()),
        );
        projects.retain(|p| !p.is_empty());
        let reach = start
            .checked_sub(jiff::SignedDuration::from_hours(24 * SCAN_MARGIN_DAYS))
            .context("The sprint's start date is out of range")?;
        let since = jiff::tz::Offset::UTC.to_datetime(reach).date().to_string();

        let mut ids: Vec<String> = members.iter().map(|i| i.id.clone()).collect();
        let mut seen: HashSet<String> = ids.iter().cloned().collect();
        if projects.is_empty() {
            incomplete.push(
                "No project could be told for the board, so issues removed from the sprint were \
                 not looked for; name their projects"
                    .to_string(),
            );
        } else {
            let list = projects
                .iter()
                .map(|p| jql_literal(p))
                .collect::<Vec<_>>()
                .join(", ");
            let jql =
                format!("project in ({list}) AND updated >= \"{since}\" ORDER BY updated DESC");
            let (recent, more) = self.search_found(&jql, options.scan_limit, &[]).await?;
            if more {
                incomplete.push(format!(
                    "Only the {} most recently updated issues were searched for ones removed \
                     from the sprint, and more were updated since it started; raise the scan \
                     limit (0 searches them all)",
                    options.scan_limit
                ));
            }
            ids.extend(
                recent
                    .into_iter()
                    .map(|i| i.id)
                    .filter(|id| seen.insert(id.clone())),
            );
        }

        let mut sprint_changes = self
            .bulk_fetch_field_changes(&ids, &[&sprint_field])
            .await?;
        let members: HashSet<String> = members.into_iter().map(|i| i.id).collect();
        let relevant: Vec<String> = ids
            .iter()
            .filter(|id| {
                members.contains(*id)
                    || sprint_changes.get(*id).is_some_and(|changes| {
                        changes.iter().any(|c| {
                            holds(c.from.as_deref(), sprint_id) || holds(c.to.as_deref(), sprint_id)
                        })
                    })
            })
            .cloned()
            .collect();

        let mut wanted: Vec<String> = ["summary", "status", "issuetype", "created"]
            .map(str::to_string)
            .into();
        wanted.push(sprint_field.clone());
        wanted.extend(estimate_field.clone());
        let entries = self.bulk_fetch_issue_envelopes(&relevant, &wanted).await?;
        let mut unread = Vec::new();
        let mut subjects = BTreeMap::new();
        let mut subtasks = BTreeSet::new();
        for entry in entries {
            match entry.outcome {
                BulkOutcome::Read(issue) => {
                    let (subject, subtask) =
                        Subject::read(&issue, &sprint_field, estimate_field.as_deref())?;
                    if subtask {
                        if subject.sprints.iter().any(|s| s.id == sprint_id) {
                            subtasks.insert(subject.key);
                        }
                    } else {
                        subjects.insert(issue.id, subject);
                    }
                }
                BulkOutcome::Failed(_) => unread.push(entry.key),
            }
        }
        if !unread.is_empty() {
            incomplete.push(format!(
                "Issues (by ID) that are or were in the sprint could not be read: {}",
                unread.join(", ")
            ));
        }

        let history_ids: Vec<String> = subjects.keys().cloned().collect();
        let mut history_fields = vec!["status"];
        history_fields.extend(estimate_field.as_deref());
        let mut history = self
            .bulk_fetch_field_changes(&history_ids, &history_fields)
            .await?;
        let subjects: Vec<Subject> = subjects
            .into_iter()
            .map(|(id, mut subject)| {
                subject.changes = sprint_changes.remove(&id).unwrap_or_default();
                subject
                    .changes
                    .extend(history.remove(&id).unwrap_or_default());
                subject.changes.sort_by_key(|c| c.at);
                subject
            })
            .collect();

        let frame = Frame {
            sprint_id,
            start,
            end: read_to,
            sprint_field: &sprint_field,
            estimate_field: estimate_field.as_deref(),
            done: &done,
            categories: &categories,
        };
        let computed = compute(&subjects, &frame);
        incomplete.extend(computed.incomplete);
        let summary = summarize(&computed.issues, estimate_field.is_some());

        Ok(SprintReport {
            complete: incomplete.is_empty(),
            incomplete_reasons: incomplete,
            warnings: computed.warnings,
            sprint,
            board_id,
            start: rfc3339_secs(start),
            end: rfc3339_secs(end),
            estimate,
            done_statuses,
            summary,
            issues: computed.issues,
            subtasks_not_counted: subtasks.into_iter().collect(),
            scanned: Scanned {
                projects: projects.into_iter().collect(),
                updated_since: since,
                issues: ids.len(),
            },
            limitations: LIMITATIONS.map(str::to_string).into(),
        })
    }

    /// The issues `jql` matches, up to `limit` (`0` for all), with `fields`,
    /// and whether more match.
    async fn search_found(
        &self,
        jql: &str,
        limit: u32,
        fields: &[&str],
    ) -> Result<(Vec<Found>, bool)> {
        let url = format!("{}/rest/api/3/search/jql", self.instance_url());
        let limit = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };
        let fields = if fields.is_empty() {
            &["id"][..]
        } else {
            fields
        };
        let mut found: Vec<Found> = Vec::new();
        let mut tokens = HashSet::new();
        let mut token: Option<String> = None;
        loop {
            let page_size = (limit - found.len()).min(SEARCH_PAGE_SIZE as usize);
            let mut body = serde_json::json!({
                "jql": jql,
                "maxResults": page_size,
                "fields": fields,
            });
            if let Some(token) = &token {
                body["nextPageToken"] = serde_json::json!(token);
            }
            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to send the sprint report's issue search")?;
            let page: FoundPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse the sprint report's issue search response",
            )
            .await?;
            let over = found.len() + page.issues.len() > limit;
            found.extend(page.issues.into_iter().take(page_size));
            match page.next_page_token.filter(|t| !t.is_empty()) {
                None => return Ok((found, over)),
                Some(_) if found.len() >= limit => return Ok((found, true)),
                Some(next) => {
                    if !tokens.insert(next.clone()) {
                        bail!(
                            "Jira gave a search page token it had given before, so the issues \
                             were not read to the end"
                        );
                    }
                    token = Some(next);
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::sprint_report::{
        board_config, mount_issues, mount_setup, serve, site, sprint,
    };
    use crate::test_support::writes_sent;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    async fn report(server: &MockServer, options: &SprintReportOptions) -> Result<SprintReport> {
        client(server).sprint_report(42, options).await
    }

    async fn failure(server: &MockServer) -> String {
        let error = report(server, &SprintReportOptions::default())
            .await
            .unwrap_err();
        format!("{error:#}")
    }

    fn keys(bucket: &Bucket) -> Vec<&str> {
        bucket.keys.iter().map(String::as_str).collect()
    }

    fn issue<'a>(report: &'a SprintReport, key: &str) -> &'a SprintReportIssue {
        report.issues.iter().find(|i| i.key == key).unwrap()
    }

    // ── the whole report ───────────────────────────────────────────

    #[tokio::test]
    async fn a_closed_sprint_is_read_as_it_was() {
        let server = site().await;
        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();

        assert!(report.complete, "{:?}", report.incomplete_reasons);
        assert_eq!(report.end, "2026-01-19T09:00:00Z");
        assert_eq!(report.done_statuses, ["Done"]);
        assert_eq!(report.estimate.as_ref().unwrap().unit, "points");
        assert_eq!(report.subtasks_not_counted, ["PROJ-6"]);
        assert_eq!(report.scanned.projects, ["PROJ"]);
        assert_eq!(report.scanned.updated_since, "2026-01-03");
        assert_eq!(report.scanned.issues, 8);

        let summary = &report.summary;
        assert_eq!(keys(&summary.committed), ["PROJ-1", "PROJ-2", "PROJ-3"]);
        assert_eq!(summary.committed.points, Some(10.0));
        assert_eq!(keys(&summary.committed_completed), ["PROJ-1"]);
        assert_eq!(keys(&summary.added), ["PROJ-4", "PROJ-5"]);
        assert_eq!(summary.added.points, Some(9.0));
        assert_eq!(keys(&summary.removed), ["PROJ-3"]);
        assert_eq!(keys(&summary.completed), ["PROJ-1", "PROJ-5"]);
        // Done after the sprint closed, so not completed in it.
        assert_eq!(keys(&summary.not_completed), ["PROJ-2", "PROJ-4"]);
        assert_eq!(summary.not_completed.points, Some(18.0));
        assert_eq!(summary.final_scope.points, Some(22.0));
        // 8 to 13 on PROJ-4.
        assert_eq!(summary.estimate_change, Some(5.0));
        assert_eq!(summary.by_status_category.to_do.points, Some(18.0));
        assert_eq!(summary.by_status_category.done.points, Some(4.0));
        assert_eq!(summary.carried_in.issues, 0);

        let carried = issue(&report, "PROJ-2");
        assert_eq!(
            carried.status, "To Do",
            "the status before the later change"
        );
        assert_eq!(carried.later_sprints[0].id, 43);
        let added = issue(&report, "PROJ-4");
        assert_eq!(added.added_at.as_deref(), Some("2026-01-10T09:00:00Z"));
        assert_eq!(added.estimate_at_entry, Some(8.0));
        assert_eq!(added.estimate, Some(13.0));
        let removed = issue(&report, "PROJ-3");
        assert_eq!(removed.outcome, SprintOutcome::Removed);
        // As when it was removed, not as at the sprint's end.
        assert_eq!(removed.status, "To Do");
        assert_eq!(removed.status_category.as_deref(), Some("new"));
        assert_eq!(removed.estimate, Some(2.0));
        assert_eq!(removed.removed_at.as_deref(), Some("2026-01-10T09:00:00Z"));
        assert_eq!(report.limitations.len(), LIMITATIONS.len());

        // Issues updated since the start, the most recently updated first, so
        // that a scan cut short drops the ones least likely to matter.
        let searched: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/rest/api/3/search/jql")
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["jql"].clone())
            .collect();
        assert_eq!(
            searched,
            [
                "sprint = 42",
                "project in (\"PROJ\") AND updated >= \"2026-01-03\" ORDER BY updated DESC",
            ]
        );

        // Every request is a read.
        let sent = writes_sent(&server).await;
        assert!(
            sent.iter()
                .all(|r| r.ends_with("/search/jql") || r.ends_with("/bulkfetch")),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn an_estimate_field_can_be_named_and_a_board_may_have_none() {
        let server = site().await;
        let options = SprintReportOptions {
            points_field: Some("timeoriginalestimate".to_string()),
            projects: vec![" other ".to_string(), String::new()],
            ..SprintReportOptions::default()
        };
        let named = report(&server, &options).await.unwrap();
        let estimate = named.estimate.unwrap();
        assert_eq!(
            (estimate.name.as_str(), estimate.unit),
            ("Original estimate", "seconds")
        );
        assert_eq!(named.scanned.projects, ["OTHER", "PROJ"]);
        assert_eq!(named.summary.committed.unestimated, 3);

        let server = MockServer::start().await;
        let mut config = board_config();
        config["estimation"] = json!({"type": "issueCount"});
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/board/3/configuration",
            config,
        )
        .await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("closed"),
        )
        .await;
        mount_setup(&server).await;
        mount_issues(&server).await;
        let counted = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(counted.estimate.is_none());
        assert_eq!(counted.summary.committed.points, None);
        assert_eq!(counted.summary.estimate_change, None);
        assert_eq!(counted.summary.committed.issues, 3);
    }

    #[tokio::test]
    async fn an_active_sprint_is_read_to_its_latest_change() {
        let server = MockServer::start().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("active"),
        )
        .await;
        mount_setup(&server).await;
        // Stamped ahead of this machine's clock, as by a site whose clock is.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_partial_json(
                json!({"fieldIds": ["status", "customfield_10016"]}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"issueChangeLogs": [
                    {"issueId": "1002", "changeHistories": [{"id": "23",
                        "created": "2999-01-01T00:00:00.000+0000",
                        "items": [{"field": "status", "fieldId": "status", "from": "1",
                                   "fromString": "To Do", "to": "10", "toString": "Done"}]}]}
                ]})),
            )
            .mount(&server)
            .await;
        mount_issues(&server).await;
        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(keys(&report.summary.completed).contains(&"PROJ-2"));
    }

    #[tokio::test]
    async fn a_start_date_after_the_completion_makes_the_report_incomplete() {
        let server = MockServer::start().await;
        let mut body = sprint("closed");
        body["startDate"] = json!("2026-03-01T00:00:00.000Z");
        serve(&server, "GET", "/rest/agile/1.0/sprint/42", body).await;
        mount_setup(&server).await;
        mount_issues(&server).await;
        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(!report.complete);
        assert!(report.incomplete_reasons[0].contains("start date is after its end"));
    }

    #[tokio::test]
    async fn a_sprint_completed_as_it_started_is_complete() {
        let server = MockServer::start().await;
        let mut body = sprint("closed");
        body["completeDate"] = body["startDate"].clone();
        serve(&server, "GET", "/rest/agile/1.0/sprint/42", body).await;
        mount_setup(&server).await;
        mount_issues(&server).await;
        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(report.complete, "{:?}", report.incomplete_reasons);
    }

    #[tokio::test]
    async fn the_projects_of_the_sprints_issues_are_searched_too() {
        let server = MockServer::start().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("closed"),
        )
        .await;
        mount_setup(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"jql": "sprint = 42"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{"id": "1", "fields": {"project": {"key": "OTHER"}}}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"jql":
                "project in (\"OTHER\", \"PROJ\") AND updated >= \"2026-01-03\" \
                 ORDER BY updated DESC"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": []})))
            .expect(1)
            .mount(&server)
            .await;
        mount_issues(&server).await;

        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert_eq!(report.scanned.projects, ["OTHER", "PROJ"]);
    }

    #[tokio::test]
    async fn a_points_field_that_is_blank_or_unknown_is_refused() {
        let server = site().await;
        let refused = |field: &str| SprintReportOptions {
            points_field: Some(field.to_string()),
            ..SprintReportOptions::default()
        };
        let error = report(&server, &refused("  ")).await.unwrap_err();
        assert!(error.to_string().contains("blank"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());

        for unknown in ["customfield_999", "-summary"] {
            let error = report(&server, &refused(unknown)).await.unwrap_err();
            assert!(
                error.to_string().contains("Unknown points field"),
                "{error}"
            );
        }
        let by_name = report(&server, &refused(" Story Points ")).await.unwrap();
        assert_eq!(by_name.estimate.unwrap().field_id, "customfield_10016");
    }

    #[tokio::test]
    async fn a_scan_cut_short_makes_the_report_incomplete() {
        let server = site().await;
        let options = SprintReportOptions {
            scan_limit: 2,
            ..SprintReportOptions::default()
        };
        let report = report(&server, &options).await.unwrap();
        assert!(!report.complete);
        assert!(
            report.incomplete_reasons[0].starts_with("Only the 2 most recently updated"),
            "{:?}",
            report.incomplete_reasons
        );
    }

    #[tokio::test]
    async fn an_issue_that_cannot_be_read_makes_the_report_incomplete() {
        let server = MockServer::start().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("closed"),
        )
        .await;
        mount_setup(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [],
                "issueErrors": [{"id": "1001", "errorMessage": "Gone"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"jql": "sprint = 42"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{"id": "1001"}]
            })))
            .mount(&server)
            .await;
        serve(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            json!({"issues": []}),
        )
        .await;
        serve(
            &server,
            "POST",
            "/rest/api/3/changelog/bulkfetch",
            json!({"issueChangeLogs": []}),
        )
        .await;

        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(!report.complete);
        assert!(report.incomplete_reasons[0].contains("1001"));
    }

    #[tokio::test]
    async fn a_change_without_a_readable_time_is_an_error() {
        let server = MockServer::start().await;
        serve(
            &server,
            "POST",
            "/rest/api/3/changelog/bulkfetch",
            json!({"issueChangeLogs": [{"issueId": "1", "changeHistories": [
                {"id": "9", "items": []}
            ]}]}),
        )
        .await;
        let error = client(&server)
            .bulk_fetch_field_changes(&["1".to_string()], &["status"])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no readable time for change 9"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn without_a_project_removed_issues_are_not_looked_for() {
        let server = MockServer::start().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("closed"),
        )
        .await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/board/3/project",
            json!({"values": [], "isLast": true}),
        )
        .await;
        mount_setup(&server).await;
        serve(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            json!({"issues": []}),
        )
        .await;

        let report = report(&server, &SprintReportOptions::default())
            .await
            .unwrap();
        assert!(!report.complete);
        assert!(report.incomplete_reasons[0].contains("name their projects"));
        assert!(report.issues.is_empty());
    }

    #[tokio::test]
    async fn every_page_of_a_search_is_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"nextPageToken": "two"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"issues": [{"id": "2"}]})),
            )
            .mount(&server)
            .await;
        serve(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            json!({"issues": [{"id": "1"}], "nextPageToken": "two"}),
        )
        .await;
        let client = client(&server);

        let (found, more) = client.search_found("x", 0, &[]).await.unwrap();
        assert_eq!((found.len(), more), (2, false));
        // Stopping at the limit with a page left says so.
        let (found, more) = client.search_found("x", 1, &[]).await.unwrap();
        assert_eq!((found.len(), more), (1, true));
    }

    #[tokio::test]
    async fn a_page_token_given_twice_is_an_error() {
        let server = MockServer::start().await;
        serve(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            json!({"issues": [], "nextPageToken": "again"}),
        )
        .await;
        let error = client(&server)
            .search_found("x", 0, &[])
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("given before"), "{error}");
    }

    // ── refusals ───────────────────────────────────────────────────

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        let error = crate::test_support::pat_client(&server.uri())
            .sprint_report(42, &SprintReportOptions::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("sprint report"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A site whose sprint 42 is `body`, and nothing else unless mounted.
    async fn sprint_only(body: Value) -> MockServer {
        let server = MockServer::start().await;
        serve(&server, "GET", "/rest/agile/1.0/sprint/42", body).await;
        server
    }

    #[tokio::test]
    async fn a_sprint_that_cannot_be_reported_on_is_refused() {
        let future = sprint_only(sprint("future")).await;
        assert!(failure(&future).await.contains("has not started"));

        let mut body = sprint("active");
        body["startDate"] = Value::Null;
        let server = sprint_only(body).await;
        assert!(failure(&server).await.contains("no readable start date"));

        let mut body = sprint("closed");
        body["completeDate"] = json!("not a date");
        let server = sprint_only(body).await;
        assert!(failure(&server)
            .await
            .contains("no readable completion date"));

        let mut body = sprint("closed");
        body["originBoardId"] = Value::Null;
        let server = sprint_only(body).await;
        assert!(failure(&server).await.contains("which board"));
    }

    #[tokio::test]
    async fn a_board_without_a_done_column_and_a_site_without_sprints_are_errors() {
        let server = sprint_only(sprint("closed")).await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/board/3/configuration",
            json!({"id": 3, "name": "b", "columnConfig": {"columns": []}}),
        )
        .await;
        assert!(failure(&server).await.contains("no column with statuses"));

        let server = sprint_only(sprint("closed")).await;
        serve(&server, "GET", "/rest/api/3/field", json!([])).await;
        mount_setup(&server).await;
        assert!(failure(&server).await.contains("no Sprint field"));
    }

    // ── histories ──────────────────────────────────────────────────

    const SPRINT: u64 = 7;

    fn at(day: u32) -> Timestamp {
        format!("2026-01-{day:02}T00:00:00Z").parse().unwrap()
    }

    fn change(day: u32, field: &str, from: &str, to: &str) -> FieldChange {
        let value = |v: &str| Some(v.to_string());
        FieldChange {
            at: at(day),
            field_id: field.to_string(),
            from: value(from),
            from_string: value(from),
            to: value(to),
            to_string: value(to),
        }
    }

    fn subject(key: &str, in_sprint: bool, changes: Vec<FieldChange>) -> Subject {
        Subject {
            key: key.to_string(),
            summary: String::new(),
            issue_type: "Task".to_string(),
            created: at(1),
            status_id: "open".to_string(),
            status_name: "open".to_string(),
            estimate: Some(1.0),
            sprints: if in_sprint {
                vec![SprintRef {
                    id: SPRINT,
                    name: String::new(),
                    state: "active".to_string(),
                    complete_date: None,
                }]
            } else {
                Vec::new()
            },
            changes,
        }
    }

    /// Computes a sprint running from day 10 to day 20, `done` its done
    /// status.
    fn computed(subjects: &[Subject]) -> Computed {
        let done = HashSet::from(["done".to_string()]);
        let categories = HashMap::from([
            ("done".to_string(), "done".to_string()),
            ("shipped".to_string(), "done".to_string()),
            ("open".to_string(), "new".to_string()),
        ]);
        let frame = Frame {
            sprint_id: SPRINT,
            start: at(10),
            end: at(20),
            sprint_field: "sprint",
            estimate_field: Some("points"),
            done: &done,
            categories: &categories,
        };
        compute(subjects, &frame)
    }

    #[test]
    fn only_issues_in_the_sprint_between_start_and_end_are_reported() {
        let out = computed(&[
            // Removed before the start.
            subject(
                "P-1",
                false,
                vec![change(2, "sprint", "", "7"), change(3, "sprint", "7", "")],
            ),
            // Added after the end.
            subject("P-2", true, vec![change(25, "sprint", "", "7")]),
            // Another sprint whose ID contains this one's digit.
            subject("P-3", false, vec![change(12, "sprint", "", "17")]),
            // Created after the end.
            Subject {
                created: at(22),
                ..subject("P-4", true, Vec::new())
            },
        ]);
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(out.incomplete.is_empty(), "{:?}", out.incomplete);
    }

    #[test]
    fn moving_out_and_back_leaves_an_issue_in_the_sprint() {
        let out = computed(&[
            subject(
                "P-10",
                true,
                vec![
                    change(5, "sprint", "", "7"),
                    change(12, "sprint", "7", ""),
                    change(14, "sprint", "", "7"),
                ],
            ),
            subject(
                "P-9",
                false,
                vec![
                    change(12, "sprint", "3", "3, 7"),
                    change(13, "sprint", "3, 7", "3"),
                    change(14, "sprint", "3", "3, 7"),
                    change(15, "sprint", "3, 7", "3"),
                ],
            ),
        ]);
        // By number, not by text.
        let [added, kept] = out.issues.as_slice() else {
            panic!("{:?}", out.issues)
        };
        assert_eq!(added.key, "P-9");
        assert_eq!(added.outcome, SprintOutcome::Removed);
        assert_eq!(added.added_at.as_deref(), Some("2026-01-12T00:00:00Z"));
        assert_eq!(added.removed_at.as_deref(), Some("2026-01-15T00:00:00Z"));
        assert!(kept.committed);
        assert_eq!(kept.outcome, SprintOutcome::NotCompleted);
        assert_eq!(kept.removed_at, None);
    }

    #[test]
    fn done_before_entry_is_completed_outside_unless_reopened_in_the_sprint() {
        let done_early = vec![change(5, "status", "open", "done")];
        let reopened = vec![
            change(5, "status", "open", "done"),
            change(12, "status", "done", "open"),
            change(14, "status", "open", "done"),
        ];
        let out = computed(&[
            subject("P-1", true, done_early),
            subject("P-2", true, reopened),
        ]);
        assert_eq!(out.issues[0].outcome, SprintOutcome::CompletedOutsideSprint);
        assert_eq!(out.issues[1].outcome, SprintOutcome::Completed);
        // Done at the start, so neither was committed to.
        assert!(out
            .issues
            .iter()
            .all(|i| i.done_before_start && !i.committed));
        let summary = summarize(&out.issues, true);
        assert_eq!(summary.committed.issues, 0);
        assert_eq!(summary.committed_completed.issues, 0);
        assert_eq!(summary.done_before_start.points, Some(2.0));
        assert_eq!(summary.added.issues, 0);
        assert_eq!(summary.estimate_change, Some(0.0));
    }

    #[test]
    fn an_issue_done_at_the_start_and_reopened_is_not_completed() {
        let out = computed(&[subject(
            "P-1",
            true,
            vec![
                change(5, "status", "open", "done"),
                change(12, "status", "done", "open"),
            ],
        )]);
        assert!(out.issues[0].done_before_start);
        assert_eq!(out.issues[0].outcome, SprintOutcome::NotCompleted);
    }

    /// Each instant is inside the sprint or outside it as documented: in the
    /// sprint at the start is what was so at that instant, and a change at the
    /// end is one the outcome sees.
    #[test]
    fn a_change_at_the_start_or_the_end_is_on_the_documented_side() {
        let created = |key: &str, day| Subject {
            created: at(day),
            ..subject(key, true, Vec::new())
        };
        let out = computed(&[
            subject("P-1", true, vec![change(10, "sprint", "", "7")]),
            subject("P-2", false, vec![change(10, "sprint", "7", "")]),
            subject("P-3", false, vec![change(20, "sprint", "7", "")]),
            subject("P-4", true, vec![change(20, "sprint", "", "7")]),
            created("P-5", 10),
            created("P-6", 20),
            subject("P-7", true, vec![change(20, "status", "open", "done")]),
            subject("P-8", true, vec![change(10, "status", "open", "done")]),
            subject(
                "P-9",
                true,
                vec![
                    change(12, "sprint", "", "7"),
                    change(12, "status", "open", "done"),
                ],
            ),
        ]);
        let by_key = |key: &str| out.issues.iter().find(|i| i.key == key);
        let day = |d| Some(rfc3339_secs(at(d)));

        assert!(by_key("P-1").unwrap().committed);
        assert!(by_key("P-2").is_none(), "gone by the start");
        let removed = by_key("P-3").unwrap();
        assert!(removed.committed);
        assert_eq!(removed.removed_at, day(20));
        assert_eq!(by_key("P-4").unwrap().added_at, day(20));
        assert!(by_key("P-5").unwrap().committed);
        assert_eq!(by_key("P-6").unwrap().added_at, day(20));
        assert_eq!(by_key("P-7").unwrap().outcome, SprintOutcome::Completed);
        assert!(by_key("P-8").unwrap().done_before_start);
        assert_eq!(
            by_key("P-9").unwrap().outcome,
            SprintOutcome::CompletedOutsideSprint
        );
        assert!(out.incomplete.is_empty(), "{:?}", out.incomplete);
    }

    #[test]
    fn a_sprint_completed_after_the_start_date_is_still_an_earlier_one() {
        let closed = |id, day| SprintRef {
            id,
            name: format!("S{id}"),
            state: "closed".to_string(),
            complete_date: Some(at(day).to_string()),
        };
        // Carried over on day 11, though the sprint was dated from day 10.
        let mut carried = subject("P-1", true, vec![change(11, "sprint", "5", "5, 7")]);
        carried.sprints.push(closed(5, 11));
        // Moved on to sprint 8, which was completed within this one's time.
        let mut moved = subject(
            "P-2",
            false,
            vec![change(5, "sprint", "", "7"), change(12, "sprint", "7", "8")],
        );
        moved.sprints.push(closed(8, 18));
        let out = computed(&[carried, moved]);
        let ids = |s: &[OtherSprint]| s.iter().map(|s| s.id).collect::<Vec<_>>();

        assert_eq!(ids(&out.issues[0].earlier_sprints), [5]);
        assert!(out.issues[0].later_sprints.is_empty());
        assert!(out.issues[1].earlier_sprints.is_empty());
        assert_eq!(ids(&out.issues[1].later_sprints), [8]);
        assert_eq!(summarize(&out.issues, true).carried_in.keys, ["P-1"]);
        assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
        assert!(
            out.warnings[0].contains("completion of sprint 5 (S5)"),
            "{:?}",
            out.warnings
        );
    }

    #[test]
    fn a_sprint_completed_at_the_start_date_is_an_earlier_one_without_warning() {
        let mut carried = subject("P-1", true, Vec::new());
        carried.sprints.push(SprintRef {
            id: 5,
            name: "S5".to_string(),
            state: "closed".to_string(),
            complete_date: Some(at(10).to_string()),
        });
        let out = computed(&[carried]);
        assert_eq!(out.issues[0].earlier_sprints[0].id, 5);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    #[test]
    fn estimates_and_statuses_are_those_of_the_moment() {
        let out = computed(&[subject(
            "P-1",
            true,
            vec![
                change(11, "points", "", "3"),
                change(12, "status", "open", "shipped"),
                change(25, "points", "3", "40"),
                change(25, "status", "shipped", "done"),
            ],
        )]);
        let issue = &out.issues[0];
        assert_eq!((issue.estimate_at_entry, issue.estimate), (None, Some(3.0)));
        assert_eq!(issue.status, "shipped");
        // In the done category, but not in the done column.
        assert_eq!(issue.outcome, SprintOutcome::NotCompleted);
        assert!(out.warnings[0].contains("shipped"), "{:?}", out.warnings);
    }

    #[test]
    fn a_history_that_cannot_be_trusted_is_said() {
        let out = computed(&[
            subject("P-1", false, vec![change(5, "sprint", "", "7")]),
            subject("P-2", true, vec![change(12, "points", "1", "lots")]),
        ]);
        assert!(out.incomplete[0].contains("P-1"), "{:?}", out.incomplete);
        assert!(out.incomplete[1].contains("P-2"), "{:?}", out.incomplete);
        assert_eq!(out.issues[1].estimate, None);
    }

    #[test]
    fn earlier_sprints_are_those_completed_before_the_start() {
        let other = |id, state: &str, day: Option<u32>| SprintRef {
            id,
            name: format!("S{id}"),
            state: state.to_string(),
            complete_date: day.map(|d| at(d).to_string()),
        };
        let mut carried = subject("P-1", true, Vec::new());
        carried.sprints.extend([
            other(5, "closed", Some(9)),
            other(8, "closed", Some(21)),
            other(9, "future", None),
        ]);
        let out = computed(&[carried]);
        let ids = |s: &[OtherSprint]| s.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&out.issues[0].earlier_sprints), [5]);
        assert_eq!(ids(&out.issues[0].later_sprints), [8, 9]);
        let summary = summarize(&out.issues, true);
        assert_eq!(summary.carried_in.issues, 1);
        assert_eq!(summary.by_status_category.to_do.issues, 1);
    }

    #[test]
    fn a_status_of_no_known_category_is_counted_apart() {
        let out = computed(&[Subject {
            status_id: "gone".to_string(),
            ..subject("P-1", true, Vec::new())
        }]);
        let summary = summarize(&out.issues, true);
        assert_eq!(summary.by_status_category.unknown.issues, 1);
    }

    #[test]
    fn sums_of_fractions_are_rounded() {
        assert_eq!(rounded(0.1 + 0.2), 0.3);
    }

    #[test]
    fn a_sparse_issue_reads_and_one_without_a_creation_time_does_not() {
        let envelope = |fields: Value| -> JiraIssueEnvelope {
            serde_json::from_value(json!({"id": "1", "key": "P-1", "fields": fields})).unwrap()
        };
        let (subject, subtask) = Subject::read(
            &envelope(json!({"created": "2026-01-01T00:00:00.000+0000"})),
            "sprint",
            None,
        )
        .unwrap();
        assert!(!subtask && subject.sprints.is_empty() && subject.estimate.is_none());

        let error = Subject::read(&envelope(json!({})), "sprint", None).unwrap_err();
        assert!(error.to_string().contains("no creation time"), "{error}");
        let bad = json!({"created": "2026-01-01T00:00:00.000+0000", "sprint": "seven"});
        let error = Subject::read(&envelope(bad), "sprint", None).unwrap_err();
        assert!(error.to_string().contains("Sprint field"), "{error}");
    }

    #[test]
    fn outcome_names_match_their_serialized_form() {
        for outcome in [
            SprintOutcome::Completed,
            SprintOutcome::CompletedOutsideSprint,
            SprintOutcome::NotCompleted,
            SprintOutcome::Removed,
        ] {
            assert_eq!(json!(outcome), json!(outcome.as_str()));
        }
    }
}
