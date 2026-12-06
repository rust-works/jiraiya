//! Time in status, cycle time, and lead time computed from Jira issue
//! changelogs (rust-works/jiraiya#457).
//!
//! Built on Jira Cloud's bulk read endpoints (`POST /rest/api/3/issue/bulkfetch`
//! and `POST /rest/api/3/changelog/bulkfetch` filtered with
//! `fieldIds: ["status"]`), JQL search (`POST /rest/api/3/search/jql`), and
//! the status catalog (`GET /rest/api/3/status`). Jira Server and Data Center
//! (personal access tokens) are out of scope and refused before sending any
//! request.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk_read::{BulkOutcome, StatusChangeRaw};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{JiraIssueEnvelope, JiraSearchResponse};
use crate::atlassian::search::parse_timestamp;
use crate::utils::time::rfc3339;

/// Feature label used when refusing Jira Server/Data Center PAT clients.
const FEATURE: &str = "Computing Jira time in status";

/// Fields requested from `issue/bulkfetch` and `search/jql`.
const METRICS_FIELDS: [&str; 4] = ["summary", "status", "created", "resolutiondate"];

/// Maximum issues requested per page of `POST /rest/api/3/search/jql`.
const SEARCH_PAGE_SIZE: u32 = 100;

/// How the issues to analyze are selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeInStatusSelection {
    /// Explicit issue keys or IDs.
    Keys(Vec<String>),
    /// Issues matching a JQL query, up to `limit` (`0` for unlimited).
    Jql {
        /// Raw JQL query string.
        query: String,
        /// Maximum number of issues to fetch (`0` for unlimited).
        limit: u32,
    },
}

/// Optional status overrides controlling cycle time and lead time boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeInStatusOptions {
    /// Status names (case-insensitive) or IDs that start cycle time.
    /// When empty, defaults to Jira's `"indeterminate"` (In Progress) category.
    pub start_statuses: Vec<String>,
    /// Status names (case-insensitive) or IDs that complete lead and cycle time.
    /// When empty, defaults to Jira's `"done"` (Done) category.
    pub done_statuses: Vec<String>,
}

impl TimeInStatusOptions {
    /// Trimmed, non-empty start status filters.
    fn normalized_start(&self) -> Vec<String> {
        normalize_filters(&self.start_statuses)
    }

    /// Trimmed, non-empty done status filters.
    fn normalized_done(&self) -> Vec<String> {
        normalize_filters(&self.done_statuses)
    }
}

/// Full time-in-status, cycle time, and lead time report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TimeInStatusReport {
    /// Evaluation timestamp in RFC 3339 UTC used to close open status intervals
    /// and compute issue age.
    pub as_of: String,
    /// Per-issue metrics, in selection order.
    pub issues: Vec<IssueTimeInStatus>,
    /// Aggregate metrics across all analyzed issues (present when `issues` is
    /// non-empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<TimeInStatusSummary>,
    /// Total matching issues (approximate for truncated JQL queries).
    pub total: u32,
    /// True when a JQL `--limit` stopped before all matching issues were read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub has_more: bool,
    /// Keys that could not be read or analyzed without failing the whole batch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<IssueMetricsError>,
}

/// A key that could not be read or analyzed in a batch request.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IssueMetricsError {
    /// Issue key or ID as requested.
    pub key: String,
    /// Human-readable reason it failed.
    pub error: String,
}

/// Time-in-status, lead time, and cycle time metrics for a single Jira issue.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IssueTimeInStatus {
    /// Current issue key.
    pub key: String,
    /// Issue summary.
    pub summary: String,
    /// Current status display name.
    pub current_status: String,
    /// Jira status category key of the current status (`new`, `indeterminate`,
    /// `done`, or `undefined`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_status_category: Option<String>,
    /// Issue creation timestamp (RFC 3339 UTC).
    pub created: String,
    /// First instant work started for cycle time (RFC 3339 UTC), if reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Completion instant for lead/cycle time (RFC 3339 UTC), if completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// Issue's Jira `resolutiondate` field (RFC 3339 UTC), when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_date: Option<String>,
    /// Human-readable elapsed time since `created`.
    pub age: String,
    /// Elapsed seconds since `created`.
    pub age_seconds: u64,
    /// Human-readable lead time (`completed_at - created`), when completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_time: Option<String>,
    /// Lead time in seconds, when completed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_time_seconds: Option<u64>,
    /// Human-readable cycle time (`completed_at - started_at`), when both
    /// timestamps exist and `completed_at >= started_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_time: Option<String>,
    /// Cycle time in seconds, when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_time_seconds: Option<u64>,
    /// Number of status transitions recorded in the changelog.
    pub transition_count: usize,
    /// Aggregated duration per visited status, ordered by first appearance.
    pub statuses: Vec<StatusDuration>,
}

/// Time spent by one issue in a single status (aggregated across revisits).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StatusDuration {
    /// Status display name.
    pub status: String,
    /// Jira status category key (`new`, `indeterminate`, `done`, `undefined`),
    /// when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Human-readable total elapsed time in this status.
    pub duration: String,
    /// Total elapsed seconds in this status.
    pub seconds: u64,
    /// Number of times the issue entered this status.
    pub visits: u32,
    /// Whether this is the issue's current status.
    pub current: bool,
    /// First time the issue entered this status (RFC 3339 UTC).
    pub first_entered: String,
    /// Most recent time the issue left this status (RFC 3339 UTC), or `None`
    /// while `current` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_exited: Option<String>,
}

/// Cohort-level summary across analyzed issues.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TimeInStatusSummary {
    /// Number of issues successfully analyzed.
    pub issue_count: usize,
    /// Number of analyzed issues with a computed lead time (completed).
    pub completed_count: usize,
    /// Distribution of lead times across completed issues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_time: Option<DurationStats>,
    /// Distribution of cycle times across completed issues with a start time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_time: Option<DurationStats>,
    /// Per-status totals, means, and medians across all issues that visited
    /// each status, sorted by `total_seconds` descending then `status`
    /// ascending.
    pub by_status: Vec<StatusAggregate>,
}

/// Distribution summary for a set of durations.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DurationStats {
    /// Number of issues included in this statistic.
    pub count: usize,
    /// Shortest duration (human-readable).
    pub min: String,
    /// Shortest duration in seconds.
    pub min_seconds: u64,
    /// Median (50th percentile) duration (human-readable).
    pub median: String,
    /// Median duration in seconds.
    pub median_seconds: u64,
    /// 85th percentile (nearest-rank) duration (human-readable).
    pub p85: String,
    /// 85th percentile duration in seconds.
    pub p85_seconds: u64,
    /// Arithmetic mean duration (human-readable).
    pub mean: String,
    /// Arithmetic mean duration in seconds.
    pub mean_seconds: u64,
    /// Longest duration (human-readable).
    pub max: String,
    /// Longest duration in seconds.
    pub max_seconds: u64,
}

/// Aggregated time spent in one status across a set of issues.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StatusAggregate {
    /// Status display name.
    pub status: String,
    /// Jira status category key, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Number of issues that spent time in this status.
    pub issue_count: usize,
    /// Combined time across all issues (human-readable).
    pub total: String,
    /// Combined time across all issues in seconds.
    pub total_seconds: u64,
    /// Mean time per issue that visited this status (human-readable).
    pub mean: String,
    /// Mean time per issue in seconds.
    pub mean_seconds: u64,
    /// Median time per issue that visited this status (human-readable).
    pub median: String,
    /// Median time per issue in seconds.
    pub median_seconds: u64,
}

// ── internal wire & lookup types ───────────────────────────────────────────

/// Deserialized `fields.status` object on a Jira issue.
#[derive(Debug, Deserialize)]
struct IssueStatusField {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    status_category: Option<IssueStatusCategoryField>,
}

#[derive(Debug, Deserialize)]
struct IssueStatusCategoryField {
    #[serde(default)]
    key: Option<String>,
}

/// Extracted metadata for one issue, ready for timeline computation.
#[derive(Debug, Clone)]
pub(crate) struct IssueMetadata {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) summary: String,
    pub(crate) created: Timestamp,
    pub(crate) resolution_date: Option<Timestamp>,
    pub(crate) current_status_id: Option<String>,
    pub(crate) current_status_name: String,
    pub(crate) current_status_category: Option<String>,
}

/// Lookup table resolving status IDs and names to Jira status categories.
#[derive(Debug, Default)]
pub(crate) struct StatusCatalog {
    by_id: HashMap<String, String>,
    by_name_lower: HashMap<String, String>,
}

impl StatusCatalog {
    /// Builds a catalog from `AtlassianClient::status_lookup` output.
    pub(crate) fn from_lookup(lookup: HashMap<String, (Option<String>, Option<String>)>) -> Self {
        let mut catalog = Self::default();
        for (id, (name, category)) in lookup {
            if let Some(cat) = category {
                catalog.by_id.insert(id, cat.clone());
                if let Some(name) = name {
                    catalog
                        .by_name_lower
                        .entry(name.to_ascii_lowercase())
                        .or_insert(cat);
                }
            }
        }
        catalog
    }

    /// Enriches the catalog with the status observed directly on an issue.
    pub(crate) fn record_status(&mut self, id: Option<&str>, name: &str, category: Option<&str>) {
        let Some(cat) = category else {
            return;
        };
        if let Some(id) = id.filter(|s| !s.is_empty()) {
            self.by_id
                .entry(id.to_string())
                .or_insert_with(|| cat.to_string());
        }
        if !name.is_empty() {
            self.by_name_lower
                .entry(name.to_ascii_lowercase())
                .or_insert_with(|| cat.to_string());
        }
    }

    /// Resolves a status's category key by ID first, then case-insensitive name.
    pub(crate) fn category(&self, id: Option<&str>, name: &str) -> Option<String> {
        if let Some(id) = id.filter(|s| !s.is_empty()) {
            if let Some(cat) = self.by_id.get(id) {
                return Some(cat.clone());
            }
        }
        if !name.is_empty() {
            if let Some(cat) = self.by_name_lower.get(&name.to_ascii_lowercase()) {
                return Some(cat.clone());
            }
        }
        None
    }
}

// ── client entry points ────────────────────────────────────────────────────

impl AtlassianClient {
    /// Computes time in status, cycle time, and lead time for the issues named
    /// by `selection`, evaluated as of `Timestamp::now()`.
    ///
    /// Jira Cloud only; refused under a personal access token (Server/Data
    /// Center) before any request is sent.
    ///
    /// # Errors
    ///
    /// When signed in with a PAT, when the selection is empty/invalid, when
    /// Jira rejects the JQL query, or when a bulk API request fails.
    pub async fn get_time_in_status(
        &self,
        selection: &TimeInStatusSelection,
        options: &TimeInStatusOptions,
    ) -> Result<TimeInStatusReport> {
        self.get_time_in_status_at(selection, options, Timestamp::now())
            .await
    }

    /// Deterministic core of [`Self::get_time_in_status`], accepting an
    /// explicit evaluation instant `as_of`.
    pub(crate) async fn get_time_in_status_at(
        &self,
        selection: &TimeInStatusSelection,
        options: &TimeInStatusOptions,
        as_of: Timestamp,
    ) -> Result<TimeInStatusReport> {
        self.require_jira_cloud(FEATURE, ServerDcGap::CloudOnly)?;

        let mut errors = Vec::new();
        let (envelopes, total, has_more) = match selection {
            TimeInStatusSelection::Keys(raw_keys) => {
                let keys = dedupe_trimmed(raw_keys);
                if keys.is_empty() {
                    bail!("Provide at least one issue key or a JQL query.");
                }
                let fields: Vec<String> = METRICS_FIELDS.iter().map(|s| (*s).to_string()).collect();
                let entries = self.bulk_fetch_issue_envelopes(&keys, &fields).await?;
                let mut seen_ids = HashSet::new();
                let mut found = Vec::with_capacity(entries.len());
                for entry in entries {
                    match entry.outcome {
                        BulkOutcome::Read(env) => {
                            if seen_ids.insert(env.id.clone()) {
                                found.push(env);
                            }
                        }
                        BulkOutcome::Failed(error) => {
                            errors.push(IssueMetricsError {
                                key: entry.key,
                                error,
                            });
                        }
                    }
                }
                let count = u32::try_from(found.len()).unwrap_or(u32::MAX);
                (found, count, false)
            }
            TimeInStatusSelection::Jql { query, limit } => {
                let jql = query.trim();
                if jql.is_empty() {
                    bail!("JQL query must not be empty.");
                }
                self.validate_jql(jql).await?;
                self.search_envelopes_for_metrics(jql, *limit).await?
            }
        };

        let mut metas = Vec::with_capacity(envelopes.len());
        for envelope in envelopes {
            match extract_metadata(envelope) {
                Ok(meta) => metas.push(meta),
                Err((key, reason)) => errors.push(IssueMetricsError { key, error: reason }),
            }
        }

        if metas.is_empty() {
            return Ok(TimeInStatusReport {
                as_of: rfc3339(as_of),
                issues: Vec::new(),
                summary: None,
                total,
                has_more,
                errors,
            });
        }

        let issue_ids: Vec<String> = metas.iter().map(|m| m.id.clone()).collect();
        let mut status_changelogs = self.bulk_fetch_status_changelogs(&issue_ids).await?;

        let lookup = self.status_lookup().await.unwrap_or_else(|err| {
            tracing::warn!("Could not read Jira's status list for status category lookup: {err:#}");
            HashMap::new()
        });
        let mut catalog = StatusCatalog::from_lookup(lookup);
        for meta in &metas {
            catalog.record_status(
                meta.current_status_id.as_deref(),
                &meta.current_status_name,
                meta.current_status_category.as_deref(),
            );
        }

        let issues: Vec<IssueTimeInStatus> = metas
            .iter()
            .map(|meta| {
                let changes = status_changelogs.remove(&meta.id).unwrap_or_default();
                compute_issue_metrics(meta, &changes, &catalog, options, as_of)
            })
            .collect();
        let summary = compute_summary(&issues);

        Ok(TimeInStatusReport {
            as_of: rfc3339(as_of),
            issues,
            summary,
            total,
            has_more,
            errors,
        })
    }

    /// Pages `POST /rest/api/3/search/jql` returning raw [`JiraIssueEnvelope`]s
    /// with [`METRICS_FIELDS`].
    async fn search_envelopes_for_metrics(
        &self,
        jql: &str,
        limit: u32,
    ) -> Result<(Vec<JiraIssueEnvelope>, u32, bool)> {
        let url = self.jira_api_url("search/jql");
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all_issues = Vec::new();
        let mut next_token: Option<String> = None;

        loop {
            let remaining = effective_limit.saturating_sub(all_issues.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(SEARCH_PAGE_SIZE);
            let mut body = serde_json::json!({
                "jql": jql,
                "maxResults": page_size,
                "fields": METRICS_FIELDS,
            });
            if let Some(ref token) = next_token {
                body["nextPageToken"] = Value::String(token.clone());
            }

            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to send search request to JIRA API")?;
            let page: JiraSearchResponse = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA search response",
            )
            .await?;

            let page_count = page.issues.len();
            all_issues.extend(page.issues);
            next_token = page
                .next_page_token
                .filter(|t| !t.is_empty() && page_count > 0);
            if next_token.is_none() {
                break;
            }
        }

        let returned = u32::try_from(all_issues.len()).unwrap_or(u32::MAX);
        let has_more = next_token.is_some();
        let total = if has_more {
            match self.approximate_count(jql).await {
                Ok(counted) => u32::try_from(counted.count)
                    .unwrap_or(u32::MAX)
                    .max(returned),
                Err(err) => {
                    tracing::debug!("Could not count the matching issues: {err:#}");
                    returned
                }
            }
        } else {
            returned
        };

        Ok((all_issues, total, has_more))
    }
}

/// Extracts [`IssueMetadata`] from a raw [`JiraIssueEnvelope`].
fn extract_metadata(mut envelope: JiraIssueEnvelope) -> Result<IssueMetadata, (String, String)> {
    let key = envelope.key;
    let id = envelope.id;

    let summary = envelope
        .fields
        .remove("summary")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();

    let created_raw = envelope
        .fields
        .remove("created")
        .and_then(|v| v.as_str().map(String::from))
        .ok_or_else(|| {
            (
                key.clone(),
                "Jira omitted the `created` timestamp for this issue".to_string(),
            )
        })?;
    let created = parse_timestamp(&created_raw).ok_or_else(|| {
        (
            key.clone(),
            format!("Could not parse `created` timestamp {created_raw:?}"),
        )
    })?;

    let resolution_date = envelope
        .fields
        .remove("resolutiondate")
        .and_then(|v| v.as_str().and_then(parse_timestamp));

    let status_field: Option<IssueStatusField> = envelope
        .fields
        .remove("status")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v).ok());
    let (current_status_id, current_status_name, current_status_category) = match status_field {
        Some(s) => (
            s.id,
            s.name.unwrap_or_else(|| "Unknown".to_string()),
            s.status_category.and_then(|c| c.key),
        ),
        None => (None, "Unknown".to_string(), None),
    };

    Ok(IssueMetadata {
        id,
        key,
        summary,
        created,
        resolution_date,
        current_status_id,
        current_status_name,
        current_status_category,
    })
}

// ── pure computation engine ────────────────────────────────────────────────

/// One contiguous time interval spent in a status.
#[derive(Debug, Clone)]
struct StatusInterval {
    status_id: Option<String>,
    status_name: String,
    category: Option<String>,
    entered_at: Timestamp,
    left_at: Option<Timestamp>,
    seconds: u64,
}

impl StatusInterval {
    fn matches_any(&self, filters: &[String]) -> bool {
        filters.iter().any(|f| {
            self.status_id.as_deref() == Some(f.as_str())
                || self.status_name.eq_ignore_ascii_case(f)
        })
    }

    fn is_category(&self, wanted: &str) -> bool {
        self.category
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(wanted))
    }
}

/// Computes time in status, lead time, and cycle time for a single issue from
/// its metadata and chronologically ordered status transitions.
pub(crate) fn compute_issue_metrics(
    meta: &IssueMetadata,
    changes: &[StatusChangeRaw],
    catalog: &StatusCatalog,
    options: &TimeInStatusOptions,
    as_of: Timestamp,
) -> IssueTimeInStatus {
    let intervals = build_intervals(meta, changes, catalog, as_of);

    // Aggregate intervals by status name (preserving first-appearance order).
    let mut order: Vec<String> = Vec::new();
    let mut by_status: HashMap<String, StatusDuration> = HashMap::new();
    for interval in &intervals {
        let entry = by_status
            .entry(interval.status_name.clone())
            .or_insert_with(|| {
                order.push(interval.status_name.clone());
                StatusDuration {
                    status: interval.status_name.clone(),
                    category: interval.category.clone(),
                    duration: String::new(),
                    seconds: 0,
                    visits: 0,
                    current: false,
                    first_entered: rfc3339(interval.entered_at),
                    last_exited: None,
                }
            });
        entry.seconds = entry.seconds.saturating_add(interval.seconds);
        entry.visits = entry.visits.saturating_add(1);
        if entry.category.is_none() {
            entry.category.clone_from(&interval.category);
        }
        if let Some(exited) = interval.left_at {
            entry.current = false;
            entry.last_exited = Some(rfc3339(exited));
        } else {
            entry.current = true;
            entry.last_exited = None;
        }
    }
    let statuses: Vec<StatusDuration> = order
        .into_iter()
        .filter_map(|name| {
            let mut dur = by_status.remove(&name)?;
            dur.duration = format_elapsed_duration(dur.seconds);
            Some(dur)
        })
        .collect();

    let start_filters = options.normalized_start();
    let done_filters = options.normalized_done();

    let started_ts = find_started_at(&intervals, &start_filters);
    let completed_ts = find_completed_at(&intervals, &done_filters);

    let age_seconds = elapsed_seconds(meta.created, as_of);
    let lead_time_seconds = completed_ts.map(|done| elapsed_seconds(meta.created, done));
    let cycle_time_seconds = match (started_ts, completed_ts) {
        (Some(start), Some(done)) if done >= start => Some(elapsed_seconds(start, done)),
        _ => None,
    };

    IssueTimeInStatus {
        key: meta.key.clone(),
        summary: meta.summary.clone(),
        current_status: meta.current_status_name.clone(),
        current_status_category: meta.current_status_category.clone().or_else(|| {
            catalog.category(meta.current_status_id.as_deref(), &meta.current_status_name)
        }),
        created: rfc3339(meta.created),
        started_at: started_ts.map(rfc3339),
        completed_at: completed_ts.map(rfc3339),
        resolution_date: meta.resolution_date.map(rfc3339),
        age: format_elapsed_duration(age_seconds),
        age_seconds,
        lead_time: lead_time_seconds.map(format_elapsed_duration),
        lead_time_seconds,
        cycle_time: cycle_time_seconds.map(format_elapsed_duration),
        cycle_time_seconds,
        transition_count: changes.len(),
        statuses,
    }
}

/// Builds contiguous status intervals from `[created, as_of]`.
fn build_intervals(
    meta: &IssueMetadata,
    changes: &[StatusChangeRaw],
    catalog: &StatusCatalog,
    as_of: Timestamp,
) -> Vec<StatusInterval> {
    if changes.is_empty() {
        let category = meta.current_status_category.clone().or_else(|| {
            catalog.category(meta.current_status_id.as_deref(), &meta.current_status_name)
        });
        return vec![StatusInterval {
            status_id: meta.current_status_id.clone(),
            status_name: meta.current_status_name.clone(),
            category,
            entered_at: meta.created,
            left_at: None,
            seconds: elapsed_seconds(meta.created, as_of),
        }];
    }

    let mut intervals = Vec::with_capacity(changes.len() + 1);
    let mut cursor = meta.created;

    let first = &changes[0];
    let mut cur_id = first.from_id.as_deref();
    let mut cur_name = first
        .from_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| meta.current_status_name.clone());

    for change in changes {
        let end = change.at.max(cursor);
        let category = catalog.category(cur_id, &cur_name);
        intervals.push(StatusInterval {
            status_id: cur_id.map(String::from),
            status_name: cur_name,
            category,
            entered_at: cursor,
            left_at: Some(end),
            seconds: elapsed_seconds(cursor, end),
        });
        cursor = end;
        cur_id = change.to_id.as_deref();
        cur_name = change
            .to_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| meta.current_status_name.clone());
    }

    // Use the issue's authoritative current status name/category when the
    // final transition matches it (or when Jira renamed the status in place).
    let final_id = cur_id
        .map(String::from)
        .or_else(|| meta.current_status_id.clone());
    let final_name = if meta.current_status_id.is_some()
        && final_id == meta.current_status_id
        && !meta.current_status_name.is_empty()
    {
        meta.current_status_name.clone()
    } else {
        cur_name
    };
    let final_category = if final_id == meta.current_status_id
        || final_name.eq_ignore_ascii_case(&meta.current_status_name)
    {
        meta.current_status_category
            .clone()
            .or_else(|| catalog.category(final_id.as_deref(), &final_name))
    } else {
        catalog.category(final_id.as_deref(), &final_name)
    };

    intervals.push(StatusInterval {
        status_id: final_id,
        status_name: final_name,
        category: final_category,
        entered_at: cursor,
        left_at: None,
        seconds: elapsed_seconds(cursor, as_of),
    });

    intervals
}

/// First instant work started: either matching `start_filters` or Jira's
/// `"indeterminate"` (In Progress) category.
fn find_started_at(intervals: &[StatusInterval], start_filters: &[String]) -> Option<Timestamp> {
    intervals
        .iter()
        .find(|iv| {
            if start_filters.is_empty() {
                iv.is_category("indeterminate")
            } else {
                iv.matches_any(start_filters)
            }
        })
        .map(|iv| iv.entered_at)
}

/// Completion instant:
/// - Default (`done_filters` empty): if the final (current) interval is in the
///   `"done"` category, the `entered_at` of the earliest interval in that
///   contiguous final `"done"` stretch. Reopened issues return `None`.
/// - Custom (`done_filters` non-empty): the `entered_at` of the earliest
///   interval in the contiguous matching stretch containing the last matching
///   interval (supporting both terminal and intermediate milestone statuses).
fn find_completed_at(intervals: &[StatusInterval], done_filters: &[String]) -> Option<Timestamp> {
    if done_filters.is_empty() {
        if !intervals.last()?.is_category("done") {
            return None;
        }
        let mut idx = intervals.len() - 1;
        while idx > 0 && intervals[idx - 1].is_category("done") {
            idx -= 1;
        }
        Some(intervals[idx].entered_at)
    } else {
        let mut idx = intervals
            .iter()
            .rposition(|iv| iv.matches_any(done_filters))?;
        while idx > 0 && intervals[idx - 1].matches_any(done_filters) {
            idx -= 1;
        }
        Some(intervals[idx].entered_at)
    }
}

/// Computes cohort-level summary statistics across `issues`.
pub(crate) fn compute_summary(issues: &[IssueTimeInStatus]) -> Option<TimeInStatusSummary> {
    if issues.is_empty() {
        return None;
    }

    let lead_times: Vec<u64> = issues.iter().filter_map(|i| i.lead_time_seconds).collect();
    let cycle_times: Vec<u64> = issues.iter().filter_map(|i| i.cycle_time_seconds).collect();

    let mut status_samples: HashMap<String, (Option<String>, Vec<u64>)> = HashMap::new();
    for issue in issues {
        for s in &issue.statuses {
            let entry = status_samples
                .entry(s.status.clone())
                .or_insert_with(|| (s.category.clone(), Vec::new()));
            if entry.0.is_none() {
                entry.0.clone_from(&s.category);
            }
            entry.1.push(s.seconds);
        }
    }

    let mut by_status: Vec<StatusAggregate> = status_samples
        .into_iter()
        .map(|(status, (category, mut samples))| {
            samples.sort_unstable();
            let issue_count = samples.len();
            let total_u128: u128 = samples.iter().map(|&v| u128::from(v)).sum();
            let total_seconds = u64::try_from(total_u128).unwrap_or(u64::MAX);
            let mean_seconds = mean_of(&samples);
            let median_seconds = median_of_sorted(&samples);
            StatusAggregate {
                status,
                category,
                issue_count,
                total: format_elapsed_duration(total_seconds),
                total_seconds,
                mean: format_elapsed_duration(mean_seconds),
                mean_seconds,
                median: format_elapsed_duration(median_seconds),
                median_seconds,
            }
        })
        .collect();

    by_status.sort_by(|a, b| {
        b.total_seconds
            .cmp(&a.total_seconds)
            .then_with(|| a.status.cmp(&b.status))
    });

    Some(TimeInStatusSummary {
        issue_count: issues.len(),
        completed_count: lead_times.len(),
        lead_time: compute_duration_stats(&lead_times),
        cycle_time: compute_duration_stats(&cycle_times),
        by_status,
    })
}

/// Computes `min`, `median`, `p85`, `mean`, and `max` for `values`.
pub(crate) fn compute_duration_stats(values: &[u64]) -> Option<DurationStats> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let count = sorted.len();
    let min_seconds = sorted[0];
    let max_seconds = sorted[count - 1];
    let median_seconds = median_of_sorted(&sorted);
    let p85_seconds = percentile_nearest_rank(&sorted, 85);
    let mean_seconds = mean_of(&sorted);

    Some(DurationStats {
        count,
        min: format_elapsed_duration(min_seconds),
        min_seconds,
        median: format_elapsed_duration(median_seconds),
        median_seconds,
        p85: format_elapsed_duration(p85_seconds),
        p85_seconds,
        mean: format_elapsed_duration(mean_seconds),
        mean_seconds,
        max: format_elapsed_duration(max_seconds),
        max_seconds,
    })
}

/// Non-negative elapsed seconds between `start` and `end`.
fn elapsed_seconds(start: Timestamp, end: Timestamp) -> u64 {
    u64::try_from(end.duration_since(start).as_secs()).unwrap_or(0)
}

/// Arithmetic mean (rounded to nearest second) without overflowing `u64`.
fn mean_of(values: &[u64]) -> u64 {
    let n = values.len() as u128;
    let sum: u128 = values.iter().map(|&v| u128::from(v)).sum();
    u64::try_from((sum + n / 2) / n).unwrap_or(u64::MAX)
}

/// Median of a non-empty ascending slice.
fn median_of_sorted(sorted: &[u64]) -> u64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        let sum = u128::from(sorted[n / 2 - 1]) + u128::from(sorted[n / 2]);
        u64::try_from(sum / 2).unwrap_or(u64::MAX)
    }
}

/// Nearest-rank percentile (`p` in `1..=100`) of a non-empty ascending slice.
fn percentile_nearest_rank(sorted: &[u64], p: usize) -> u64 {
    let n = sorted.len();
    let rank = (p * n).div_ceil(100);
    sorted[rank.saturating_sub(1).min(n - 1)]
}

/// Formats an elapsed wall-clock duration in compact human-readable form.
///
/// Uses 24-hour calendar days (e.g., `"0s"`, `"45s"`, `"1m 30s"`, `"2h 15m"`,
/// `"3d 4h 20m"`). Seconds are omitted once the duration is at least one hour.
#[must_use]
pub fn format_elapsed_duration(total_seconds: u64) -> String {
    if total_seconds == 0 {
        return "0s".to_string();
    }
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;

    let mut parts = Vec::with_capacity(3);
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if days == 0 && hours == 0 && seconds > 0 {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

/// Trims and deduplicates a list of keys, preserving first-seen order.
fn dedupe_trimmed(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Trims status filter strings and drops blanks.
fn normalize_filters(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).unwrap()
    }

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn standard_catalog() -> StatusCatalog {
        let mut map = HashMap::new();
        map.insert("1".into(), (Some("To Do".into()), Some("new".into())));
        map.insert(
            "3".into(),
            (Some("In Progress".into()), Some("indeterminate".into())),
        );
        map.insert(
            "10002".into(),
            (Some("In Review".into()), Some("indeterminate".into())),
        );
        map.insert("10001".into(), (Some("Done".into()), Some("done".into())));
        map.insert("6".into(), (Some("Closed".into()), Some("done".into())));
        StatusCatalog::from_lookup(map)
    }

    fn base_meta(created: &str, status_id: &str, status_name: &str, cat: &str) -> IssueMetadata {
        IssueMetadata {
            id: "10001".into(),
            key: "PROJ-1".into(),
            summary: "Sample issue".into(),
            created: ts(created),
            resolution_date: None,
            current_status_id: Some(status_id.into()),
            current_status_name: status_name.into(),
            current_status_category: Some(cat.into()),
        }
    }

    fn change(
        at: &str,
        from_id: Option<&str>,
        from_name: Option<&str>,
        to_id: Option<&str>,
        to_name: Option<&str>,
    ) -> StatusChangeRaw {
        StatusChangeRaw {
            at: ts(at),
            from_id: from_id.map(String::from),
            from_name: from_name.map(String::from),
            to_id: to_id.map(String::from),
            to_name: to_name.map(String::from),
        }
    }

    // ── format_elapsed_duration ────────────────────────────────────

    #[test]
    fn formats_elapsed_durations() {
        assert_eq!(format_elapsed_duration(0), "0s");
        assert_eq!(format_elapsed_duration(45), "45s");
        assert_eq!(format_elapsed_duration(60), "1m");
        assert_eq!(format_elapsed_duration(90), "1m 30s");
        assert_eq!(format_elapsed_duration(3_600), "1h");
        assert_eq!(format_elapsed_duration(3_665), "1h 1m");
        assert_eq!(format_elapsed_duration(86_400), "1d");
        assert_eq!(format_elapsed_duration(90_000), "1d 1h");
        assert_eq!(format_elapsed_duration(90_060), "1d 1h 1m");
        assert_eq!(format_elapsed_duration(172_800 + 1800), "2d 30m");
    }

    // ── duration stats ─────────────────────────────────────────────

    #[test]
    fn duration_stats_empty_single_even_odd() {
        assert!(compute_duration_stats(&[]).is_none());

        let one = compute_duration_stats(&[120]).unwrap();
        assert_eq!(one.count, 1);
        assert_eq!(one.min_seconds, 120);
        assert_eq!(one.median_seconds, 120);
        assert_eq!(one.p85_seconds, 120);
        assert_eq!(one.mean_seconds, 120);
        assert_eq!(one.max_seconds, 120);

        let even = compute_duration_stats(&[400, 100, 300, 200]).unwrap();
        assert_eq!(even.count, 4);
        assert_eq!(even.min_seconds, 100);
        assert_eq!(even.median_seconds, 250);
        assert_eq!(even.p85_seconds, 400);
        assert_eq!(even.mean_seconds, 250);
        assert_eq!(even.max_seconds, 400);

        let ten = compute_duration_stats(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100]).unwrap();
        assert_eq!(ten.median_seconds, 55);
        assert_eq!(ten.p85_seconds, 90);
        assert_eq!(ten.mean_seconds, 55);
    }

    // ── compute_issue_metrics edge cases ───────────────────────────

    #[test]
    fn issue_with_no_status_changes_in_todo() {
        let meta = base_meta("2026-04-01T00:00:00Z", "1", "To Do", "new");
        let metrics = compute_issue_metrics(
            &meta,
            &[],
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-02T00:00:00Z"),
        );
        assert_eq!(metrics.age_seconds, 86_400);
        assert_eq!(metrics.age, "1d");
        assert!(metrics.started_at.is_none());
        assert!(metrics.completed_at.is_none());
        assert!(metrics.lead_time_seconds.is_none());
        assert!(metrics.cycle_time_seconds.is_none());
        assert_eq!(metrics.transition_count, 0);
        assert_eq!(metrics.statuses.len(), 1);
        assert_eq!(metrics.statuses[0].status, "To Do");
        assert_eq!(metrics.statuses[0].seconds, 86_400);
        assert_eq!(metrics.statuses[0].visits, 1);
        assert!(metrics.statuses[0].current);
        assert!(metrics.statuses[0].last_exited.is_none());
    }

    #[test]
    fn issue_created_directly_in_done_has_zero_lead_time_and_no_cycle_time() {
        let meta = base_meta("2026-04-01T00:00:00Z", "10001", "Done", "done");
        let metrics = compute_issue_metrics(
            &meta,
            &[],
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T02:00:00Z"),
        );
        assert_eq!(metrics.lead_time_seconds, Some(0));
        assert_eq!(metrics.lead_time.as_deref(), Some("0s"));
        assert!(metrics.cycle_time_seconds.is_none());
        assert_eq!(metrics.statuses[0].seconds, 7_200);
    }

    #[test]
    fn standard_workflow_with_revisit_computes_totals_lead_and_cycle() {
        let meta = base_meta("2026-04-01T00:00:00Z", "10001", "Done", "done");
        let changes = vec![
            change(
                "2026-04-01T02:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("3"),
                Some("In Progress"),
            ),
            change(
                "2026-04-01T05:00:00Z",
                Some("3"),
                Some("In Progress"),
                Some("10002"),
                Some("In Review"),
            ),
            change(
                "2026-04-01T06:00:00Z",
                Some("10002"),
                Some("In Review"),
                Some("3"),
                Some("In Progress"),
            ),
            change(
                "2026-04-01T08:00:00Z",
                Some("3"),
                Some("In Progress"),
                Some("10001"),
                Some("Done"),
            ),
        ];
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T10:00:00Z"),
        );
        assert_eq!(metrics.started_at.as_deref(), Some("2026-04-01T02:00:00Z"));
        assert_eq!(
            metrics.completed_at.as_deref(),
            Some("2026-04-01T08:00:00Z")
        );
        assert_eq!(metrics.lead_time_seconds, Some(8 * 3600));
        assert_eq!(metrics.cycle_time_seconds, Some(6 * 3600));
        assert_eq!(metrics.age_seconds, 10 * 3600);
        assert_eq!(metrics.transition_count, 4);

        let names: Vec<&str> = metrics.statuses.iter().map(|s| s.status.as_str()).collect();
        assert_eq!(names, vec!["To Do", "In Progress", "In Review", "Done"]);
        assert_eq!(metrics.statuses[0].seconds, 2 * 3600);
        assert_eq!(metrics.statuses[1].seconds, 5 * 3600);
        assert_eq!(metrics.statuses[1].visits, 2);
        assert_eq!(
            metrics.statuses[1].last_exited.as_deref(),
            Some("2026-04-01T08:00:00Z")
        );
        assert_eq!(metrics.statuses[2].seconds, 3600);
        assert_eq!(metrics.statuses[3].seconds, 2 * 3600);
        assert!(metrics.statuses[3].current);
    }

    #[test]
    fn reopened_issue_has_no_completion_until_done_again() {
        let meta = base_meta("2026-04-01T00:00:00Z", "3", "In Progress", "indeterminate");
        let changes = vec![
            change(
                "2026-04-01T01:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("3"),
                Some("In Progress"),
            ),
            change(
                "2026-04-01T03:00:00Z",
                Some("3"),
                Some("In Progress"),
                Some("10001"),
                Some("Done"),
            ),
            change(
                "2026-04-01T04:00:00Z",
                Some("10001"),
                Some("Done"),
                Some("3"),
                Some("In Progress"),
            ),
        ];
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T06:00:00Z"),
        );
        assert_eq!(metrics.started_at.as_deref(), Some("2026-04-01T01:00:00Z"));
        assert!(metrics.completed_at.is_none());
        assert!(metrics.lead_time_seconds.is_none());
        assert!(metrics.cycle_time_seconds.is_none());
    }

    #[test]
    fn consecutive_done_statuses_complete_at_start_of_final_done_stretch() {
        let meta = base_meta("2026-04-01T00:00:00Z", "6", "Closed", "done");
        let changes = vec![
            change(
                "2026-04-01T01:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("3"),
                Some("In Progress"),
            ),
            change(
                "2026-04-01T02:00:00Z",
                Some("3"),
                Some("In Progress"),
                Some("10001"),
                Some("Done"),
            ),
            change(
                "2026-04-01T05:00:00Z",
                Some("10001"),
                Some("Done"),
                Some("6"),
                Some("Closed"),
            ),
        ];
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T08:00:00Z"),
        );
        assert_eq!(
            metrics.completed_at.as_deref(),
            Some("2026-04-01T02:00:00Z")
        );
        assert_eq!(metrics.lead_time_seconds, Some(2 * 3600));
        assert_eq!(metrics.cycle_time_seconds, Some(3600));
    }

    #[test]
    fn custom_start_and_done_statuses_support_milestones_and_ids() {
        let meta = base_meta("2026-04-01T00:00:00Z", "10001", "Done", "done");
        let changes = vec![
            change(
                "2026-04-01T01:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("3"),
                Some("In Progress"),
            ),
            change(
                "2026-04-01T04:00:00Z",
                Some("3"),
                Some("In Progress"),
                Some("10002"),
                Some("In Review"),
            ),
            change(
                "2026-04-01T09:00:00Z",
                Some("10002"),
                Some("In Review"),
                Some("10001"),
                Some("Done"),
            ),
        ];
        let options = TimeInStatusOptions {
            start_statuses: vec!["3".into()],        // by ID
            done_statuses: vec!["in review".into()], // milestone before Done, case-insensitive
        };
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &options,
            ts("2026-04-01T12:00:00Z"),
        );
        assert_eq!(metrics.started_at.as_deref(), Some("2026-04-01T01:00:00Z"));
        assert_eq!(
            metrics.completed_at.as_deref(),
            Some("2026-04-01T04:00:00Z")
        );
        assert_eq!(metrics.lead_time_seconds, Some(4 * 3600));
        assert_eq!(metrics.cycle_time_seconds, Some(3 * 3600));
    }

    #[test]
    fn direct_todo_to_done_without_in_progress_leaves_cycle_time_none() {
        let meta = base_meta("2026-04-01T00:00:00Z", "10001", "Done", "done");
        let changes = vec![change(
            "2026-04-01T03:00:00Z",
            Some("1"),
            Some("To Do"),
            Some("10001"),
            Some("Done"),
        )];
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T05:00:00Z"),
        );
        assert!(metrics.started_at.is_none());
        assert_eq!(metrics.lead_time_seconds, Some(3 * 3600));
        assert!(metrics.cycle_time_seconds.is_none());
    }

    #[test]
    fn clock_skew_before_created_clamps_to_zero() {
        let meta = base_meta("2026-04-01T02:00:00Z", "3", "In Progress", "indeterminate");
        let changes = vec![change(
            "2026-04-01T01:00:00Z",
            Some("1"),
            Some("To Do"),
            Some("3"),
            Some("In Progress"),
        )];
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &TimeInStatusOptions::default(),
            ts("2026-04-01T01:30:00Z"),
        );
        assert_eq!(metrics.age_seconds, 0);
        assert_eq!(metrics.statuses[0].seconds, 0);
        assert_eq!(metrics.statuses[1].seconds, 0);
    }

    #[test]
    fn custom_done_before_start_leaves_cycle_time_none() {
        let meta = base_meta(
            "2026-04-01T00:00:00Z",
            "10002",
            "In Review",
            "indeterminate",
        );
        let changes = vec![change(
            "2026-04-01T02:00:00Z",
            Some("1"),
            Some("To Do"),
            Some("10002"),
            Some("In Review"),
        )];
        let options = TimeInStatusOptions {
            start_statuses: vec!["In Review".into()],
            done_statuses: vec!["To Do".into()],
        };
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &standard_catalog(),
            &options,
            ts("2026-04-01T04:00:00Z"),
        );
        assert_eq!(metrics.lead_time_seconds, Some(0));
        assert!(metrics.cycle_time_seconds.is_none());
    }

    #[test]
    fn catalog_falls_back_to_case_insensitive_name_and_recorded_issue_status() {
        let mut catalog = StatusCatalog::from_lookup(HashMap::from([(
            "99".into(),
            (Some("In Progress".into()), Some("indeterminate".into())),
        )]));
        catalog.record_status(Some("200"), "Deployed", Some("done"));
        assert_eq!(
            catalog.category(None, "in progress").as_deref(),
            Some("indeterminate")
        );
        assert_eq!(
            catalog.category(Some("200"), "Other").as_deref(),
            Some("done")
        );
        assert_eq!(catalog.category(None, "Unknown"), None);
    }

    // ── wiremock client tests ──────────────────────────────────────

    #[tokio::test]
    async fn pat_client_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = pat_client(&server);
        let err = client
            .get_time_in_status(
                &TimeInStatusSelection::Keys(vec!["PROJ-1".into()]),
                &TimeInStatusOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("not supported on Jira Server/Data Center"),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_empty_keys_and_blank_jql() {
        let server = MockServer::start().await;
        let client = cloud_client(&server);

        let err = client
            .get_time_in_status(
                &TimeInStatusSelection::Keys(vec!["  ".into()]),
                &TimeInStatusOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at least one issue key"));

        let err = client
            .get_time_in_status(
                &TimeInStatusSelection::Jql {
                    query: "   ".into(),
                    limit: 50,
                },
                &TimeInStatusOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }

    #[tokio::test]
    async fn keys_path_uses_bulkfetch_status_field_filter_and_reports_partial_missing() {
        let server = MockServer::start().await;

        // First bulkfetch for PROJ-1 and PROJ-404 returns only PROJ-1.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["PROJ-1", "PROJ-404"],
                "fields": ["summary", "status", "created", "resolutiondate"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Fix auth",
                        "created": "2026-04-01T00:00:00.000+0000",
                        "resolutiondate": "2026-04-01T06:00:00.000+0000",
                        "status": {
                            "id": "10001",
                            "name": "Done",
                            "statusCategory": {"key": "done"}
                        }
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        // `match_chunk` probes PROJ-404 alone.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Status-only changelog bulkfetch with epoch millis and string timestamps across two pages.
        let t1 = ts("2026-04-01T02:00:00Z").as_millisecond();
        let t2 = ts("2026-04-01T06:00:00Z").as_millisecond();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["10001"],
                "maxResults": 1000,
                "fieldIds": ["status"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{
                    "issueId": "10001",
                    "changeHistories": [
                        {
                            "id": "20",
                            "created": t2,
                            "items": [
                                {"field": "status", "fieldId": "status", "from": "3", "fromString": "In Progress", "to": "10001", "toString": "Done"},
                                {"field": "assignee", "fieldId": "assignee", "from": null, "fromString": null, "to": "a", "toString": "Alice"}
                            ]
                        }
                    ]
                }],
                "nextPageToken": "page-2"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["10001"],
                "maxResults": 1000,
                "fieldIds": ["status"],
                "nextPageToken": "page-2"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{
                    "issueId": "10001",
                    "changeHistories": [
                        {
                            "id": "20",
                            "created": t2,
                            "items": [
                                {"field": "status", "fieldId": "status", "from": "3", "fromString": "In Progress", "to": "10001", "toString": "Done"}
                            ]
                        },
                        {
                            "id": "10",
                            "created": t1,
                            "items": [
                                {"field": "status", "fieldId": "status", "from": "1", "fromString": "To Do", "to": "3", "toString": "In Progress"}
                            ]
                        }
                    ]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}},
                {"id": "3", "name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                {"id": "10001", "name": "Done", "statusCategory": {"key": "done"}}
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Keys(vec![
                    "PROJ-1".into(),
                    "PROJ-404".into(),
                    "PROJ-1".into(),
                ]),
                &TimeInStatusOptions::default(),
                ts("2026-04-01T09:00:00Z"),
            )
            .await
            .unwrap();

        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].key, "PROJ-404");

        let issue = &report.issues[0];
        assert_eq!(issue.key, "PROJ-1");
        assert_eq!(issue.lead_time_seconds, Some(6 * 3600));
        assert_eq!(issue.cycle_time_seconds, Some(4 * 3600));
        assert_eq!(
            issue.resolution_date.as_deref(),
            Some("2026-04-01T06:00:00Z")
        );
        assert_eq!(issue.transition_count, 2);

        let summary = report.summary.as_ref().unwrap();
        assert_eq!(summary.issue_count, 1);
        assert_eq!(summary.completed_count, 1);
        assert_eq!(summary.by_status[0].status, "In Progress");
        assert_eq!(summary.by_status[0].total_seconds, 4 * 3600);
        assert_eq!(summary.by_status[1].status, "Done");
        assert_eq!(summary.by_status[1].total_seconds, 3 * 3600);
    }

    #[tokio::test]
    async fn jql_path_validates_paginates_and_counts_when_truncated() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "project = PROJ", "errors": []}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "project = PROJ",
                "maxResults": 1,
                "fields": ["summary", "status", "created", "resolutiondate"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "First",
                        "created": "2026-04-01T00:00:00.000+0000",
                        "status": {"id": "3", "name": "In Progress", "statusCategory": {"key": "indeterminate"}}
                    }
                }],
                "nextPageToken": "more"
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 7})))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Also test graceful degradation when GET /status fails.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Jql {
                    query: "project = PROJ".into(),
                    limit: 1,
                },
                &TimeInStatusOptions::default(),
                ts("2026-04-01T03:00:00Z"),
            )
            .await
            .unwrap();

        assert!(report.has_more);
        assert_eq!(report.total, 7);
        assert_eq!(report.issues.len(), 1);
        assert_eq!(
            report.issues[0].started_at.as_deref(),
            Some("2026-04-01T00:00:00Z")
        );
        assert_eq!(
            report.issues[0].current_status_category.as_deref(),
            Some("indeterminate")
        );
    }

    #[tokio::test]
    async fn empty_jql_result_skips_changelog_and_status_requests() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "project = EMPTY", "errors": []}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Jql {
                    query: "project = EMPTY".into(),
                    limit: 50,
                },
                &TimeInStatusOptions::default(),
                ts("2026-04-01T00:00:00Z"),
            )
            .await
            .unwrap();

        assert!(report.issues.is_empty());
        assert!(report.summary.is_none());
        assert_eq!(report.total, 0);
        assert!(!report.has_more);
    }

    #[tokio::test]
    async fn missing_created_field_is_recorded_as_issue_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {"summary": "No created"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Keys(vec!["PROJ-1".into()]),
                &TimeInStatusOptions::default(),
                ts("2026-04-01T00:00:00Z"),
            )
            .await
            .unwrap();
        assert!(report.issues.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].error.contains("created"));
    }

    #[tokio::test]
    async fn unparseable_created_and_missing_status_and_moved_dedupe() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["OLD-1", "NEW-1", "BAD-1"],
                "fields": ["summary", "status", "created", "resolutiondate"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "10001",
                        "key": "NEW-1",
                        "fields": {
                            "summary": "Moved issue",
                            "created": "2026-04-01T00:00:00Z",
                            "status": null
                        }
                    },
                    {
                        "id": "10002",
                        "key": "BAD-1",
                        "fields": {
                            "summary": "Bad date",
                            "created": "not-a-timestamp",
                            "status": {"id": "1", "name": "To Do"}
                        }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        // `match_chunk` asks for OLD-1 alone and resolves it to the same ID 10001.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["OLD-1"],
                "fields": ["summary"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{"id": "10001", "key": "NEW-1", "fields": {}}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Keys(vec!["OLD-1".into(), "NEW-1".into(), "BAD-1".into()]),
                &TimeInStatusOptions::default(),
                ts("2026-04-01T01:00:00Z"),
            )
            .await
            .unwrap();

        // OLD-1 and NEW-1 collapse into one issue; BAD-1 is reported in errors.
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.issues[0].key, "NEW-1");
        assert_eq!(report.issues[0].current_status, "Unknown");
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].key, "BAD-1");
        assert!(report.errors[0].error.contains("Could not parse"));
    }

    #[tokio::test]
    async fn jql_paginates_multiple_pages_and_falls_back_when_count_fails() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "project = P", "errors": []}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_json(json!({
                "jql": "project = P",
                "maxResults": 2,
                "fields": ["summary", "status", "created", "resolutiondate"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "1",
                    "key": "P-1",
                    "fields": {
                        "summary": "One",
                        "created": "2026-04-01T00:00:00Z",
                        "status": {"id": "1", "name": "To Do"}
                    }
                }],
                "nextPageToken": "tok-2"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_json(json!({
                "jql": "project = P",
                "maxResults": 1,
                "fields": ["summary", "status", "created", "resolutiondate"],
                "nextPageToken": "tok-2"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "2",
                    "key": "P-2",
                    "fields": {
                        "summary": "Two",
                        "created": "2026-04-01T00:00:00Z",
                        "status": {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}}
                    }
                }],
                "nextPageToken": "tok-3"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_time_in_status_at(
                &TimeInStatusSelection::Jql {
                    query: "project = P".into(),
                    limit: 2,
                },
                &TimeInStatusOptions::default(),
                ts("2026-04-01T02:00:00Z"),
            )
            .await
            .unwrap();
        assert!(report.has_more);
        assert_eq!(report.total, 2);
        assert_eq!(report.issues.len(), 2);
        assert_eq!(
            report.summary.as_ref().unwrap().by_status[0]
                .category
                .as_deref(),
            Some("new")
        );
    }

    #[test]
    fn renamed_status_consecutive_custom_done_and_catalog_none() {
        let mut catalog = standard_catalog();
        catalog.record_status(Some("999"), "NoCat", None);
        assert_eq!(catalog.category(Some("999"), "NoCat"), None);

        // Status ID 10001 was renamed from "Finished" to "Done", and custom
        // done_statuses matches consecutive intervals ["In Review", "Done"].
        let meta = base_meta("2026-04-01T00:00:00Z", "10001", "Done", "done");
        let changes = vec![
            change(
                "2026-04-01T01:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("10002"),
                Some("In Review"),
            ),
            change(
                "2026-04-01T03:00:00Z",
                Some("10002"),
                Some("In Review"),
                Some("10001"),
                Some("Finished"),
            ),
        ];
        let options = TimeInStatusOptions {
            start_statuses: vec![],
            done_statuses: vec!["In Review".into(), "Done".into()],
        };
        let metrics = compute_issue_metrics(
            &meta,
            &changes,
            &catalog,
            &options,
            ts("2026-04-01T05:00:00Z"),
        );
        assert_eq!(metrics.statuses.last().unwrap().status, "Done");
        assert_eq!(
            metrics.completed_at.as_deref(),
            Some("2026-04-01T01:00:00Z")
        );
        assert_eq!(metrics.lead_time_seconds, Some(3600));

        // Final transition to a different status than current_status falls back to catalog.
        let mismatched = base_meta("2026-04-01T00:00:00Z", "6", "Closed", "done");
        let m2 = compute_issue_metrics(
            &mismatched,
            &[change(
                "2026-04-01T01:00:00Z",
                Some("1"),
                Some("To Do"),
                Some("3"),
                Some("In Progress"),
            )],
            &catalog,
            &TimeInStatusOptions::default(),
            ts("2026-04-01T02:00:00Z"),
        );
        assert_eq!(m2.statuses.last().unwrap().status, "In Progress");
        assert_eq!(
            m2.statuses.last().unwrap().category.as_deref(),
            Some("indeterminate")
        );

        // Summary backfills category when first issue lacks it and second has it.
        let mut i1 = metrics.clone();
        i1.statuses[0].category = None;
        let mut i2 = metrics;
        i2.key = "PROJ-2".into();
        let summary = compute_summary(&[i1, i2]).unwrap();
        let todo = summary
            .by_status
            .iter()
            .find(|s| s.status == "To Do")
            .unwrap();
        assert_eq!(todo.category.as_deref(), Some("new"));
    }
}
