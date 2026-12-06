//! JIRA Cloud epic progress, hierarchy and cross-project dependency views
//! (rust-works/jiraiya#468).
//!
//! Combines `POST /rest/api/3/issue/bulkfetch` (via `AtlassianClient::read_current_issues`),
//! `POST /rest/api/3/search/jql` (`parent in (...)`), `GET /rest/api/3/project/{key}`,
//! `GET /rest/api/3/field`, and `GET /rest/agile/1.0/board/{boardId}/epic` to assemble each
//! epic's children (and optional sub-tasks), issue-count and story-point progress by Jira status
//! category, and cross-project issue-link dependencies.
//!
//! Server and Data Center are not supported; every call refuses a personal access token before
//! sending anything.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{
    listing_note, AgileEpic, JiraField, JiraIssueEnvelope, JiraProjectDetails,
};
use crate::atlassian::query_literal::jql_literal;

/// Maximum issues requested per `POST /rest/api/3/search/jql` page.
const SEARCH_PAGE_SIZE: u32 = 100;

/// Maximum parent keys placed into a single `parent in (...)` JQL query.
const PARENT_JQL_CHUNK: usize = 50;

/// Jira Cloud's built-in team-managed story point estimate schema custom type.
const STORY_POINTS_CUSTOM_SCHEMA: &str = "com.pyxis.greenhopper.jira:jsw-story-points";

/// Standard issue fields requested for epics, children and sub-tasks.
const HIERARCHY_FIELDS: [&str; 7] = [
    "summary",
    "status",
    "issuetype",
    "assignee",
    "project",
    "parent",
    "issuelinks",
];

/// How the epics to inspect are selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EpicTarget {
    /// Specific epic (or parent) issue keys.
    Keys(Vec<String>),
    /// All epics in a project, up to `limit` (`0` means unlimited).
    Project {
        /// Project key or ID.
        key: String,
        /// Maximum number of epics to inspect; `0` means unlimited.
        limit: u32,
    },
    /// Epics on an agile board, optionally filtered by `done`, up to `limit` (`0` means unlimited).
    Board {
        /// Agile board ID.
        board_id: u64,
        /// Optional `done` filter (`Some(true)` = done, `Some(false)` = not done, `None` = all).
        done: Option<bool>,
        /// Maximum number of epics to inspect; `0` means unlimited.
        limit: u32,
    },
}

/// Options controlling what [`AtlassianClient::get_epic_hierarchy`] fetches and computes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpicProgressOptions {
    /// Also fetch sub-tasks (children of each epic's direct children).
    pub include_subtasks: bool,
    /// Optional story-points field ID (e.g. `customfield_10016`) or display name
    /// (e.g. `"Story Points"`). When `None`, auto-detects Jira's story points custom fields.
    pub points_field: Option<String>,
}

/// Issue-count and optional story-point progress broken down by Jira status category.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct EpicProgress {
    /// Total child issues counted.
    pub total: u32,
    /// Issues in status category `new` (To Do).
    pub todo: u32,
    /// Issues in status category `indeterminate` (In Progress).
    pub in_progress: u32,
    /// Issues in status category `done` (Done).
    pub done: u32,
    /// Issues with no or undefined status category.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub other: u32,
    /// Percentage of issues in the `done` status category (`0.0..=100.0`, 1 decimal place).
    pub percent_done: f64,
    /// Story points breakdown, present when at least one story-points field was resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<PointsProgress>,
}

/// Story-point totals broken down by Jira status category.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PointsProgress {
    /// Sum of story points across estimated issues.
    pub total: f64,
    /// Story points in status category `new` (To Do).
    pub todo: f64,
    /// Story points in status category `indeterminate` (In Progress).
    pub in_progress: f64,
    /// Story points in status category `done` (Done).
    pub done: f64,
    /// Story points with no or undefined status category.
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub other: f64,
    /// Percentage of story points in the `done` status category (`0.0..=100.0`, 1 decimal place).
    pub percent_done: f64,
    /// Number of issues that carry a numeric story-points value.
    pub estimated_issues: u32,
    /// Number of issues without a numeric story-points value.
    pub unestimated_issues: u32,
}

/// Parent reference on an epic (for example, an Initiative above the epic).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EpicParentRef {
    /// Parent issue key.
    pub key: String,
    /// Parent summary, when Jira included it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Parent issue type name, when Jira included it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
}

/// A child issue (or sub-task) under an epic.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EpicChildIssue {
    /// Issue key (e.g. `PROJ-12`).
    pub key: String,
    /// Issue summary.
    pub summary: String,
    /// Project key the issue belongs to.
    pub project: String,
    /// Issue type name (e.g. `Story`, `Task`, `Sub-task`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Status name (e.g. `In Progress`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Status category key (`new`, `indeterminate`, `done`, or `undefined`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_category: Option<String>,
    /// Assignee display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Assignee account ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_account_id: Option<String>,
    /// Numeric story-point estimate, when set on the issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<f64>,
    /// True when this issue belongs to a different project than its epic.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cross_project: bool,
    /// Sub-tasks of this issue, populated when `include_subtasks` is true.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtasks: Vec<Self>,
}

/// A cross-project issue link touching an epic or one of its descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrossProjectDependency {
    /// Issue link ID from Jira.
    pub link_id: String,
    /// Issue key inside this epic's hierarchy.
    pub source_key: String,
    /// Project key of `source_key`.
    pub source_project: String,
    /// Link type name (e.g. `Blocks`, `Relates`).
    pub link_type: String,
    /// Perspective from `source_key`: `"outward"` or `"inward"`.
    pub direction: String,
    /// Directional label (e.g. `"blocks"` or `"is blocked by"`).
    pub relationship: String,
    /// Linked issue key in another project.
    pub target_key: String,
    /// Project key of `target_key`.
    pub target_project: String,
    /// Linked issue summary, when Jira included it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_summary: Option<String>,
    /// Linked issue status name, when Jira included it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_status: Option<String>,
    /// Linked issue status category key, when Jira included it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_status_category: Option<String>,
}

/// One epic with its children, status-category progress and cross-project dependencies.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EpicHierarchyItem {
    /// Epic key.
    pub key: String,
    /// Epic summary.
    pub summary: String,
    /// Project key of the epic.
    pub project: String,
    /// Issue type name (usually `Epic`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Status name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Status category key (`new`, `indeterminate`, `done`, or `undefined`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_category: Option<String>,
    /// Assignee display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// Assignee account ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_account_id: Option<String>,
    /// Parent issue of the epic (e.g. an Initiative), when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<EpicParentRef>,
    /// Story points on the epic itself, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points: Option<f64>,
    /// Progress across direct child issues of this epic.
    pub progress: EpicProgress,
    /// Progress across sub-tasks of this epic's children, present when
    /// `include_subtasks` is true and at least one sub-task exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtask_progress: Option<EpicProgress>,
    /// Direct child issues of this epic.
    pub children: Vec<EpicChildIssue>,
    /// Cross-project issue links touching this epic, its children or its sub-tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_project_dependencies: Vec<CrossProjectDependency>,
}

/// Top-level epic progress and hierarchy report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EpicHierarchyReport {
    /// How the epics were selected (`"keys"`, `"project KEY"`, or `"board ID"`).
    pub source: String,
    /// Story-points field ID(s) queried, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points_fields: Vec<String>,
    /// Total epics matching the selection (approximate when truncated in project mode).
    pub total_epics: u32,
    /// Whether more epics matched than `limit` allowed.
    pub has_more: bool,
    /// Combined progress across direct children of all returned epics.
    pub summary: EpicProgress,
    /// Count of unique cross-project issue links across all returned epics.
    pub cross_project_dependency_count: usize,
    /// Epics in selection order with their children, progress and dependencies.
    pub epics: Vec<EpicHierarchyItem>,
    /// Explicitly requested keys that Jira did not return (not found or no permission).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_keys: Vec<String>,
}

impl EpicHierarchyReport {
    /// Truncation note for table output when `limit` cut the epic list short.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.epics.len(), self.total_epics, self.has_more, "epics")
    }
}

/// Helper for `skip_serializing_if` on zero `u32` counts.
#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes `&T`.
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Helper for `skip_serializing_if` on zero `f64` totals.
#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes `&T`.
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// Rounds floating-point story-point sums to 3 decimal places to avoid IEEE 754 noise.
fn round_points(value: f64) -> f64 {
    let rounded = (value * 1000.0).round() / 1000.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Percentage `done / total * 100`, rounded to 1 decimal place (`0.0` when `total == 0`).
fn percent_done(done: f64, total: f64) -> f64 {
    if total <= 0.0 {
        return 0.0;
    }
    let rounded = ((done / total) * 1000.0).round() / 10.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Project key inferred from a Jira issue key (everything before `-`, e.g. `PROJ-42` -> `PROJ`).
fn project_key_from_issue_key(key: &str) -> String {
    key.split_once('-')
        .map_or_else(String::new, |(prefix, _)| prefix.to_string())
}

// ── Wire deserialization helpers ───────────────────────────────────────────

/// Page returned by `POST /rest/api/3/search/jql` keeping raw issue envelopes.
#[derive(Deserialize)]
struct RawJqlSearchPage {
    #[serde(default)]
    issues: Vec<JiraIssueEnvelope>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

/// Wire shape of an issue's `status` field.
#[derive(Deserialize)]
struct RawStatus {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    status_category: Option<RawStatusCategory>,
}

/// Wire shape of `status.statusCategory`.
#[derive(Deserialize)]
struct RawStatusCategory {
    #[serde(default)]
    key: Option<String>,
}

/// Wire shape of an issue's `issuetype` field.
#[derive(Deserialize)]
struct RawIssueType {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    subtask: bool,
}

/// Wire shape of an issue's `assignee` field.
#[derive(Deserialize)]
struct RawAssignee {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
}

/// Wire shape of an issue's `project` field.
#[derive(Deserialize)]
struct RawProject {
    #[serde(default)]
    key: Option<String>,
}

/// Wire shape of an issue's `parent` field.
#[derive(Deserialize)]
struct RawParent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    fields: Option<RawParentFields>,
}

/// Wire shape of `parent.fields`.
#[derive(Deserialize)]
struct RawParentFields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    issuetype: Option<RawIssueType>,
}

/// Wire shape of one entry in an issue's `issuelinks` array.
#[derive(Deserialize)]
struct RawIssueLink {
    #[serde(default)]
    id: String,
    #[serde(rename = "type")]
    link_type: RawLinkType,
    #[serde(rename = "outwardIssue", default)]
    outward_issue: Option<RawLinkedIssue>,
    #[serde(rename = "inwardIssue", default)]
    inward_issue: Option<RawLinkedIssue>,
}

/// Wire shape of `issuelinks[].type`.
#[derive(Deserialize)]
struct RawLinkType {
    #[serde(default)]
    name: String,
    #[serde(default)]
    inward: Option<String>,
    #[serde(default)]
    outward: Option<String>,
}

/// Wire shape of `issuelinks[].outwardIssue` or `inwardIssue`.
#[derive(Deserialize)]
struct RawLinkedIssue {
    key: String,
    #[serde(default)]
    fields: Option<RawLinkedIssueFields>,
}

/// Wire shape of `issuelinks[].{inward,outward}Issue.fields`.
#[derive(Deserialize)]
struct RawLinkedIssueFields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<RawStatus>,
    #[serde(default)]
    project: Option<RawProject>,
}

/// Parsed fields of a Jira issue used while building the hierarchy tree.
struct ParsedIssue {
    id: String,
    key: String,
    summary: String,
    project: String,
    issue_type: Option<String>,
    is_subtask: bool,
    status: Option<String>,
    status_category: Option<String>,
    assignee: Option<String>,
    assignee_account_id: Option<String>,
    parent_id: Option<String>,
    parent: Option<EpicParentRef>,
    points: Option<f64>,
    links: Vec<CrossProjectDependency>,
}

impl ParsedIssue {
    /// Extracts hierarchy fields, story points and cross-project links from a raw envelope.
    fn from_envelope(envelope: JiraIssueEnvelope, points_fields: &[String]) -> Self {
        let JiraIssueEnvelope {
            id, key, fields, ..
        } = envelope;

        let summary = fields
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let project = fields
            .get("project")
            .and_then(|v| serde_json::from_value::<RawProject>(v.clone()).ok())
            .and_then(|p| p.key)
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| project_key_from_issue_key(&key));

        let parsed_type = fields
            .get("issuetype")
            .and_then(|v| serde_json::from_value::<RawIssueType>(v.clone()).ok());
        let (issue_type, is_subtask) = match parsed_type {
            Some(t) => (t.name, t.subtask),
            None => (None, false),
        };

        let parsed_status = fields
            .get("status")
            .and_then(|v| serde_json::from_value::<RawStatus>(v.clone()).ok());
        let (status, status_category) = match parsed_status {
            Some(s) => (s.name, s.status_category.and_then(|c| c.key)),
            None => (None, None),
        };

        let parsed_assignee = fields
            .get("assignee")
            .and_then(|v| serde_json::from_value::<RawAssignee>(v.clone()).ok());
        let (assignee, assignee_account_id) = match parsed_assignee {
            Some(a) => (a.display_name, a.account_id),
            None => (None, None),
        };

        let parsed_parent = fields
            .get("parent")
            .and_then(|v| serde_json::from_value::<RawParent>(v.clone()).ok());
        let (parent_id, parent) = match parsed_parent {
            Some(p) if !p.key.is_empty() => {
                let (p_summary, p_type) = match p.fields {
                    Some(pf) => (pf.summary, pf.issuetype.and_then(|t| t.name)),
                    None => (None, None),
                };
                (
                    (!p.id.is_empty()).then_some(p.id),
                    Some(EpicParentRef {
                        key: p.key,
                        summary: p_summary,
                        issue_type: p_type,
                    }),
                )
            }
            Some(p) if !p.id.is_empty() => (Some(p.id), None),
            _ => (None, None),
        };

        let points = points_fields.iter().find_map(|field_id| {
            fields
                .get(field_id)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
        });

        let raw_links: Vec<RawIssueLink> = fields
            .get("issuelinks")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let links = extract_cross_project_links(&key, &project, raw_links);

        Self {
            id,
            key,
            summary,
            project,
            issue_type,
            is_subtask,
            status,
            status_category,
            assignee,
            assignee_account_id,
            parent_id,
            parent,
            points,
            links,
        }
    }

    /// Fallback representation when a board epic was not returned by `bulkfetch`.
    fn from_agile_epic(epic: &AgileEpic) -> Self {
        let project = project_key_from_issue_key(&epic.key);
        Self {
            id: epic.id.to_string(),
            key: epic.key.clone(),
            summary: epic.title().to_string(),
            project,
            issue_type: Some("Epic".to_string()),
            is_subtask: false,
            status: None,
            status_category: epic.done.then(|| "done".to_string()),
            assignee: None,
            assignee_account_id: None,
            parent_id: None,
            parent: None,
            points: None,
            links: Vec::new(),
        }
    }

    /// Converts this parsed issue into a child entry under an epic (or parent child).
    fn into_child(self, epic_project: &str, subtasks: Vec<EpicChildIssue>) -> EpicChildIssue {
        let cross_project = !epic_project.is_empty()
            && !self.project.is_empty()
            && !self.project.eq_ignore_ascii_case(epic_project);
        EpicChildIssue {
            key: self.key,
            summary: self.summary,
            project: self.project,
            issue_type: self.issue_type,
            status: self.status,
            status_category: self.status_category,
            assignee: self.assignee,
            assignee_account_id: self.assignee_account_id,
            points: self.points,
            cross_project,
            subtasks,
        }
    }
}

/// Extracts cross-project links from an issue's `issuelinks` array.
fn extract_cross_project_links(
    source_key: &str,
    source_project: &str,
    raw_links: Vec<RawIssueLink>,
) -> Vec<CrossProjectDependency> {
    if source_project.is_empty() {
        return Vec::new();
    }
    let mut deps = Vec::new();
    for link in raw_links {
        let (direction, relationship, target) = if let Some(target) = link.outward_issue {
            let rel = link
                .link_type
                .outward
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| link.link_type.name.clone());
            ("outward", rel, target)
        } else if let Some(target) = link.inward_issue {
            let rel = link
                .link_type
                .inward
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| link.link_type.name.clone());
            ("inward", rel, target)
        } else {
            continue;
        };

        let (target_summary, target_status, target_status_category, explicit_project) =
            match target.fields {
                Some(f) => {
                    let (st, cat) = match f.status {
                        Some(s) => (s.name, s.status_category.and_then(|c| c.key)),
                        None => (None, None),
                    };
                    (f.summary, st, cat, f.project.and_then(|p| p.key))
                }
                None => (None, None, None, None),
            };

        let target_project = explicit_project
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| project_key_from_issue_key(&target.key));
        if target_project.is_empty() || source_project.eq_ignore_ascii_case(&target_project) {
            continue;
        }

        deps.push(CrossProjectDependency {
            link_id: link.id,
            source_key: source_key.to_string(),
            source_project: source_project.to_string(),
            link_type: link.link_type.name,
            direction: direction.to_string(),
            relationship,
            target_key: target.key,
            target_project,
            target_summary,
            target_status,
            target_status_category,
        });
    }
    deps
}

/// Deduplicates cross-project dependencies within one epic by `link_id`, preferring
/// `"outward"` over `"inward"` when both ends belong to the same epic's tree.
fn deduplicate_epic_dependencies(deps: Vec<CrossProjectDependency>) -> Vec<CrossProjectDependency> {
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<CrossProjectDependency> = Vec::new();
    for dep in deps {
        if dep.link_id.is_empty() {
            out.push(dep);
            continue;
        }
        if let Some(&idx) = index_by_id.get(&dep.link_id) {
            if out[idx].direction != "outward" && dep.direction == "outward" {
                out[idx] = dep;
            }
        } else {
            index_by_id.insert(dep.link_id.clone(), out.len());
            out.push(dep);
        }
    }
    out
}

/// Computes [`EpicProgress`] over a slice of issues (`(status_category, points)`).
fn compute_progress<'a>(
    items: impl IntoIterator<Item = (Option<&'a str>, Option<f64>)>,
    track_points: bool,
) -> EpicProgress {
    let mut progress = EpicProgress::default();
    let mut pts = PointsProgress::default();

    for (category, points) in items {
        progress.total += 1;
        match category {
            Some("new") => {
                progress.todo += 1;
                if let Some(p) = points {
                    pts.todo += p;
                }
            }
            Some("indeterminate") => {
                progress.in_progress += 1;
                if let Some(p) = points {
                    pts.in_progress += p;
                }
            }
            Some("done") => {
                progress.done += 1;
                if let Some(p) = points {
                    pts.done += p;
                }
            }
            _ => {
                progress.other += 1;
                if let Some(p) = points {
                    pts.other += p;
                }
            }
        }
        if track_points {
            if let Some(p) = points {
                pts.total += p;
                pts.estimated_issues += 1;
            } else {
                pts.unestimated_issues += 1;
            }
        }
    }

    progress.percent_done = percent_done(f64::from(progress.done), f64::from(progress.total));
    if track_points {
        pts.total = round_points(pts.total);
        pts.todo = round_points(pts.todo);
        pts.in_progress = round_points(pts.in_progress);
        pts.done = round_points(pts.done);
        pts.other = round_points(pts.other);
        pts.percent_done = percent_done(pts.done, pts.total);
        progress.points = Some(pts);
    }
    progress
}

/// Selects candidate story-points field IDs from the site's field list.
fn detect_story_points_fields(
    fields: &[JiraField],
    project_id: Option<&str>,
    project_style: Option<&str>,
) -> Vec<String> {
    let prefer_jsw = project_style == Some("next-gen");
    let mut candidates: Vec<(u8, u8, &str)> = Vec::new();
    for field in fields {
        if !field.custom {
            continue;
        }
        let is_jsw = field.schema_custom.as_deref() == Some(STORY_POINTS_CUSTOM_SCHEMA);
        let is_story_points_name = field.name.eq_ignore_ascii_case("story points");
        let is_estimate_name = field.name.eq_ignore_ascii_case("story point estimate");
        let is_number = field.schema_type.as_deref() == Some("number");

        if !(is_jsw || (is_number && (is_story_points_name || is_estimate_name))) {
            continue;
        }
        // Skip fields scoped to a different project when we know the target project.
        if let (Some(target), Some(scoped)) = (project_id, field.project_id.as_deref()) {
            if scoped != target {
                continue;
            }
        }

        let scope_rank =
            u8::from(!(project_id.is_some() && field.project_id.as_deref() == project_id));
        let kind_rank = if prefer_jsw {
            if is_jsw {
                0
            } else if is_estimate_name {
                1
            } else {
                2
            }
        } else if is_story_points_name {
            0
        } else if is_jsw {
            1
        } else {
            2
        };
        candidates.push((scope_rank, kind_rank, field.id.as_str()));
    }
    candidates.sort_unstable();
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|&(_, _, id)| seen.insert(id))
        .map(|(_, _, id)| id.to_string())
        .collect()
}

/// Builds the full list of field IDs requested for epics and children.
fn requested_fields(points_fields: &[String]) -> Vec<String> {
    let mut fields: Vec<String> = HIERARCHY_FIELDS.iter().map(|s| (*s).to_string()).collect();
    for pf in points_fields {
        if !fields.iter().any(|existing| existing == pf) {
            fields.push(pf.clone());
        }
    }
    fields
}

/// Finds level-1 (epic) issue type IDs in a project, falling back to a non-subtask
/// type named `Epic` if Jira did not report `hierarchyLevel`.
fn project_epic_type_ids(project: &JiraProjectDetails) -> Vec<String> {
    let by_level: Vec<String> = project
        .issue_types
        .iter()
        .filter(|t| !t.subtask && t.hierarchy_level == Some(1))
        .map(|t| t.id.clone())
        .collect();
    if !by_level.is_empty() {
        return by_level;
    }
    project
        .issue_types
        .iter()
        .filter(|t| !t.subtask && t.name.eq_ignore_ascii_case("epic"))
        .map(|t| t.id.clone())
        .collect()
}

/// Trims and case-insensitively deduplicates requested issue keys while preserving order.
fn normalize_keys(keys: &[String]) -> Result<Vec<String>> {
    if keys.is_empty() {
        bail!("Provide at least one epic key, --project, or --board-id");
    }
    let mut out = Vec::with_capacity(keys.len());
    let mut seen = HashSet::new();
    for raw in keys {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Epic key cannot be empty");
        }
        if seen.insert(trimmed.to_ascii_uppercase()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

/// Builds a `parent in (...) ORDER BY key ASC` JQL query for a slice of parent keys.
fn children_jql(parent_keys: &[String]) -> String {
    let list = parent_keys
        .iter()
        .map(|k| jql_literal(k))
        .collect::<Vec<_>>()
        .join(", ");
    format!("parent in ({list}) ORDER BY key ASC")
}

/// Counts unique cross-project link IDs across all epics in a report.
fn unique_dependency_count(epics: &[EpicHierarchyItem]) -> usize {
    let mut seen = HashSet::new();
    let mut unkeyed = 0usize;
    for epic in epics {
        for dep in &epic.cross_project_dependencies {
            if dep.link_id.is_empty() {
                unkeyed += 1;
            } else {
                seen.insert(dep.link_id.as_str());
            }
        }
    }
    seen.len() + unkeyed
}

/// Result of resolving which epics to inspect for a target.
struct ResolvedEpics {
    source: String,
    epics: Vec<ParsedIssue>,
    total_epics: u32,
    has_more: bool,
    missing_keys: Vec<String>,
    points_fields: Vec<String>,
}

impl AtlassianClient {
    /// Reads epic progress, issue hierarchy and cross-project dependencies on Jira Cloud.
    ///
    /// Selects epics by explicit keys, project, or agile board; fetches direct children
    /// (and optionally sub-tasks) via `POST /rest/api/3/search/jql`; aggregates issue counts
    /// and story points by Jira status category; and collects cross-project issue links.
    ///
    /// # Errors
    ///
    /// Refuses Server/Data Center (PAT) before sending any request; returns an error for
    /// empty/invalid parameters, an unknown explicit `points_field`, or Jira API errors.
    pub async fn get_epic_hierarchy(
        &self,
        target: &EpicTarget,
        options: &EpicProgressOptions,
    ) -> Result<EpicHierarchyReport> {
        self.require_jira_cloud(
            "Reading Jira epic progress and hierarchy",
            ServerDcGap::CloudOnly,
        )?;

        let explicit_points = self
            .resolve_explicit_points_field(options.points_field.as_deref())
            .await?;

        let resolved = match target {
            EpicTarget::Keys(keys) => {
                let normalized = normalize_keys(keys)?;
                let points_fields = self
                    .resolve_points_fields(explicit_points, None, None)
                    .await?;
                let fields = requested_fields(&points_fields);
                let current = self.read_current_issues(&normalized, &fields).await?;
                let parsed = order_bulk_epics(&normalized, current.issues, &points_fields);
                let total_epics = parsed.len() as u32;
                ResolvedEpics {
                    source: "keys".to_string(),
                    epics: parsed,
                    total_epics,
                    has_more: false,
                    missing_keys: current.missing,
                    points_fields,
                }
            }
            EpicTarget::Project { key, limit } => {
                let project_key = key.trim();
                if project_key.is_empty() {
                    bail!("Project key cannot be empty");
                }
                let project = self.get_project(project_key).await?;
                let source = format!("project {}", project.key);
                let epic_type_ids = project_epic_type_ids(&project);
                if epic_type_ids.is_empty() {
                    let points_fields = explicit_points.unwrap_or_default();
                    return Ok(empty_report(source, points_fields, Vec::new()));
                }
                let points_fields = self
                    .resolve_points_fields(
                        explicit_points,
                        Some(&project.id),
                        project.style.as_deref(),
                    )
                    .await?;
                let fields = requested_fields(&points_fields);
                let type_list = epic_type_ids
                    .iter()
                    .map(|id| jql_literal(id))
                    .collect::<Vec<_>>()
                    .join(", ");
                let jql = format!(
                    "project = {} AND issuetype in ({type_list}) ORDER BY created ASC",
                    jql_literal(&project.key)
                );
                let (envelopes, has_more) =
                    self.search_jql_envelopes(&jql, *limit, &fields).await?;
                let returned = envelopes.len() as u32;
                let total_epics = if has_more {
                    match self.approximate_count(&jql).await {
                        Ok(counted) => u32::try_from(counted.count)
                            .unwrap_or(u32::MAX)
                            .max(returned),
                        Err(err) => {
                            tracing::debug!("Could not count matching epics: {err:#}");
                            returned
                        }
                    }
                } else {
                    returned
                };
                let epics = envelopes
                    .into_iter()
                    .map(|env| ParsedIssue::from_envelope(env, &points_fields))
                    .collect();
                ResolvedEpics {
                    source,
                    epics,
                    total_epics,
                    has_more,
                    missing_keys: Vec::new(),
                    points_fields,
                }
            }
            EpicTarget::Board {
                board_id,
                done,
                limit,
            } => {
                let source = format!("board {board_id}");
                let list = self.get_board_epics(*board_id, *done, *limit).await?;
                if list.epics.is_empty() {
                    let points_fields = explicit_points.unwrap_or_default();
                    return Ok(empty_report(source, points_fields, Vec::new()));
                }
                let points_fields = self
                    .resolve_points_fields(explicit_points, None, None)
                    .await?;
                let fields = requested_fields(&points_fields);
                let keys: Vec<String> = list.epics.iter().map(|e| e.key.clone()).collect();
                let current = self.read_current_issues(&keys, &fields).await?;
                let epics = merge_board_epics(&list.epics, current.issues, &points_fields);
                ResolvedEpics {
                    source,
                    epics,
                    total_epics: list.total,
                    has_more: list.has_more,
                    missing_keys: Vec::new(),
                    points_fields,
                }
            }
        };

        let ResolvedEpics {
            source,
            epics: parsed_epics,
            total_epics,
            has_more,
            missing_keys,
            points_fields,
        } = resolved;

        let track_points = !points_fields.is_empty();
        if parsed_epics.is_empty() {
            return Ok(empty_report(source, points_fields, missing_keys));
        }

        let fields = requested_fields(&points_fields);
        let epic_keys: Vec<String> = parsed_epics.iter().map(|e| e.key.clone()).collect();
        let child_envelopes = self.fetch_children_for_parents(&epic_keys, &fields).await?;
        let parsed_children: Vec<ParsedIssue> = child_envelopes
            .into_iter()
            .map(|env| ParsedIssue::from_envelope(env, &points_fields))
            .collect();

        let mut subtasks_by_parent: HashMap<String, Vec<ParsedIssue>> = HashMap::new();
        if options.include_subtasks {
            let parent_keys: Vec<String> = parsed_children
                .iter()
                .filter(|c| !c.is_subtask)
                .map(|c| c.key.clone())
                .collect();
            if !parent_keys.is_empty() {
                let sub_envelopes = self
                    .fetch_children_for_parents(&parent_keys, &fields)
                    .await?;
                for env in sub_envelopes {
                    let sub = ParsedIssue::from_envelope(env, &points_fields);
                    if let Some(parent_key) =
                        sub.parent.as_ref().map(|p| p.key.to_ascii_uppercase())
                    {
                        subtasks_by_parent.entry(parent_key).or_default().push(sub);
                    }
                }
            }
        }

        // Group direct children by their parent epic key (or ID fallback).
        let epic_key_by_id: HashMap<String, String> = parsed_epics
            .iter()
            .filter(|e| !e.id.is_empty())
            .map(|e| (e.id.clone(), e.key.to_ascii_uppercase()))
            .collect();
        let mut children_by_epic: HashMap<String, Vec<ParsedIssue>> = HashMap::new();
        for child in parsed_children {
            let parent_upper = child
                .parent
                .as_ref()
                .map(|p| p.key.to_ascii_uppercase())
                .or_else(|| {
                    child
                        .parent_id
                        .as_deref()
                        .and_then(|id| epic_key_by_id.get(id).cloned())
                });
            if let Some(parent_upper) = parent_upper {
                children_by_epic
                    .entry(parent_upper)
                    .or_default()
                    .push(child);
            }
        }

        let mut items = Vec::with_capacity(parsed_epics.len());
        for epic in parsed_epics {
            let epic_upper = epic.key.to_ascii_uppercase();
            let raw_children = children_by_epic.remove(&epic_upper).unwrap_or_default();

            let mut epic_deps = epic.links;
            let mut children = Vec::with_capacity(raw_children.len());
            let mut all_subtasks_stats: Vec<(Option<String>, Option<f64>)> = Vec::new();

            for mut child in raw_children {
                epic_deps.append(&mut child.links);
                let child_upper = child.key.to_ascii_uppercase();
                let raw_subs = subtasks_by_parent.remove(&child_upper).unwrap_or_default();
                let mut child_subs = Vec::with_capacity(raw_subs.len());
                for mut sub in raw_subs {
                    epic_deps.append(&mut sub.links);
                    all_subtasks_stats.push((sub.status_category.clone(), sub.points));
                    child_subs.push(sub.into_child(&epic.project, Vec::new()));
                }
                children.push(child.into_child(&epic.project, child_subs));
            }

            let progress = compute_progress(
                children
                    .iter()
                    .map(|c| (c.status_category.as_deref(), c.points)),
                track_points,
            );
            let subtask_progress = if options.include_subtasks && !all_subtasks_stats.is_empty() {
                Some(compute_progress(
                    all_subtasks_stats
                        .iter()
                        .map(|(cat, pts)| (cat.as_deref(), *pts)),
                    track_points,
                ))
            } else {
                None
            };
            let cross_project_dependencies = deduplicate_epic_dependencies(epic_deps);

            items.push(EpicHierarchyItem {
                key: epic.key,
                summary: epic.summary,
                project: epic.project,
                issue_type: epic.issue_type,
                status: epic.status,
                status_category: epic.status_category,
                assignee: epic.assignee,
                assignee_account_id: epic.assignee_account_id,
                parent: epic.parent,
                points: epic.points,
                progress,
                subtask_progress,
                children,
                cross_project_dependencies,
            });
        }

        let summary = compute_progress(
            items
                .iter()
                .flat_map(|epic| epic.children.iter())
                .map(|c| (c.status_category.as_deref(), c.points)),
            track_points,
        );
        let cross_project_dependency_count = unique_dependency_count(&items);

        Ok(EpicHierarchyReport {
            source,
            points_fields,
            total_epics,
            has_more,
            summary,
            cross_project_dependency_count,
            epics: items,
            missing_keys,
        })
    }

    /// Validates and resolves an explicitly supplied `--points-field` entry.
    async fn resolve_explicit_points_field(
        &self,
        entry: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let Some(raw) = entry else {
            return Ok(None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Points field cannot be empty");
        }
        if trimmed.starts_with(['*', '-']) {
            bail!("Points field must be a single field ID or display name, not {trimmed:?}");
        }
        let ids = self.resolve_field_ids(&[trimmed.to_string()]).await?;
        Ok(Some(ids))
    }

    /// Uses explicit points field(s) if provided, otherwise auto-detects from `GET /rest/api/3/field`.
    async fn resolve_points_fields(
        &self,
        explicit: Option<Vec<String>>,
        project_id: Option<&str>,
        project_style: Option<&str>,
    ) -> Result<Vec<String>> {
        if let Some(ids) = explicit {
            return Ok(ids);
        }
        let fields = self.get_fields().await?;
        Ok(detect_story_points_fields(
            &fields,
            project_id,
            project_style,
        ))
    }

    /// Pages `POST /rest/api/3/search/jql` up to `limit` (`0` = unlimited), returning raw envelopes
    /// and whether more issues matched.
    async fn search_jql_envelopes(
        &self,
        jql: &str,
        limit: u32,
        fields: &[String],
    ) -> Result<(Vec<JiraIssueEnvelope>, bool)> {
        let url = format!("{}/rest/api/3/search/jql", self.instance_url());
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut seen_tokens = HashSet::new();
        let mut next_token: Option<String> = None;

        loop {
            let remaining = effective_limit.saturating_sub(all.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(SEARCH_PAGE_SIZE);
            let mut body = serde_json::json!({
                "jql": jql,
                "maxResults": page_size,
                "fields": fields,
            });
            if let Some(ref token) = next_token {
                body["nextPageToken"] = Value::String(token.clone());
            }

            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to send JIRA epic hierarchy search request")?;
            let page: RawJqlSearchPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA epic hierarchy search response",
            )
            .await?;

            let page_count = page.issues.len();
            let take = remaining as usize;
            for issue in page.issues.into_iter().take(take) {
                let dedup_key = if issue.id.is_empty() {
                    issue.key.to_ascii_uppercase()
                } else {
                    issue.id.clone()
                };
                if seen_ids.insert(dedup_key) {
                    all.push(issue);
                }
            }

            next_token = page
                .next_page_token
                .filter(|token| page_count > 0 && seen_tokens.insert(token.clone()));
            if next_token.is_none() {
                break;
            }
        }

        let has_more = next_token.is_some();
        Ok((all, has_more))
    }

    /// Fetches all children of `parent_keys` in chunks of [`PARENT_JQL_CHUNK`].
    async fn fetch_children_for_parents(
        &self,
        parent_keys: &[String],
        fields: &[String],
    ) -> Result<Vec<JiraIssueEnvelope>> {
        let mut all = Vec::new();
        let mut seen_ids = HashSet::new();
        for chunk in parent_keys.chunks(PARENT_JQL_CHUNK) {
            let jql = children_jql(chunk);
            let (page_issues, _) = self.search_jql_envelopes(&jql, 0, fields).await?;
            for issue in page_issues {
                let dedup_key = if issue.id.is_empty() {
                    issue.key.to_ascii_uppercase()
                } else {
                    issue.id.clone()
                };
                if seen_ids.insert(dedup_key) {
                    all.push(issue);
                }
            }
        }
        Ok(all)
    }
}

/// Builds an empty [`EpicHierarchyReport`] for a target with zero epics.
fn empty_report(
    source: String,
    points_fields: Vec<String>,
    missing_keys: Vec<String>,
) -> EpicHierarchyReport {
    let track_points = !points_fields.is_empty();
    let summary = compute_progress(std::iter::empty(), track_points);
    EpicHierarchyReport {
        source,
        points_fields,
        total_epics: 0,
        has_more: false,
        summary,
        cross_project_dependency_count: 0,
        epics: Vec::new(),
        missing_keys,
    }
}

/// Orders bulk-fetched epics to match the user's requested key order, appending any
/// moved-key issues whose new key did not directly match a requested key.
fn order_bulk_epics(
    requested: &[String],
    envelopes: Vec<JiraIssueEnvelope>,
    points_fields: &[String],
) -> Vec<ParsedIssue> {
    let mut parsed: Vec<Option<ParsedIssue>> = envelopes
        .into_iter()
        .map(|env| Some(ParsedIssue::from_envelope(env, points_fields)))
        .collect();
    let mut ordered = Vec::with_capacity(parsed.len());
    for wanted in requested {
        if let Some(slot) = parsed.iter_mut().find(|slot| {
            slot.as_ref()
                .is_some_and(|p| p.key.eq_ignore_ascii_case(wanted) || p.id == *wanted)
        }) {
            if let Some(issue) = slot.take() {
                ordered.push(issue);
            }
        }
    }
    for issue in parsed.into_iter().flatten() {
        ordered.push(issue);
    }
    ordered
}

/// Merges board epics with their bulk-fetched envelopes, preserving board order and falling
/// back to [`AgileEpic`] metadata for any epic `bulkfetch` did not return.
fn merge_board_epics(
    board_epics: &[AgileEpic],
    envelopes: Vec<JiraIssueEnvelope>,
    points_fields: &[String],
) -> Vec<ParsedIssue> {
    let mut by_key: HashMap<String, ParsedIssue> = HashMap::with_capacity(envelopes.len());
    for env in envelopes {
        let parsed = ParsedIssue::from_envelope(env, points_fields);
        by_key.insert(parsed.key.to_ascii_uppercase(), parsed);
    }
    board_epics
        .iter()
        .map(|epic| {
            by_key
                .remove(&epic.key.to_ascii_uppercase())
                .unwrap_or_else(|| ParsedIssue::from_agile_epic(epic))
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        )
        .unwrap()
    }

    fn sample_fields_json() -> Value {
        json!([
            {"id": "summary", "name": "Summary", "custom": false, "schema": {"type": "string"}},
            {
                "id": "customfield_10016",
                "name": "Story Points",
                "custom": true,
                "schema": {"type": "number"}
            },
            {
                "id": "customfield_10028",
                "name": "Story point estimate",
                "custom": true,
                "schema": {"type": "number", "custom": "com.pyxis.greenhopper.jira:jsw-story-points"}
            }
        ])
    }

    #[tokio::test]
    async fn pat_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = pat_client(&server);
        let err = client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["PROJ-1".into()]),
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("not supported on Jira Server/Data Center"),
            "unexpected error: {err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn keys_mode_aggregates_progress_points_and_cross_project_dependencies() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_fields_json()))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "100",
                        "key": "ALPHA-1",
                        "fields": {
                            "summary": "Platform Auth",
                            "project": {"key": "ALPHA"},
                            "issuetype": {"name": "Epic", "subtask": false},
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "assignee": {"displayName": "Alice", "accountId": "acc-1"},
                            "parent": {
                                "id": "50",
                                "key": "INIT-1",
                                "fields": {
                                    "summary": "Q1 Security",
                                    "issuetype": {"name": "Initiative", "subtask": false}
                                }
                            },
                            "customfield_10016": 21.0,
                            "issuelinks": [
                                {
                                    "id": "L-1",
                                    "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                                    "outwardIssue": {
                                        "key": "INFRA-9",
                                        "fields": {
                                            "summary": "Provision gateway",
                                            "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                                        }
                                    }
                                },
                                {
                                    "id": "L-SAME",
                                    "type": {"name": "Relates", "inward": "relates to", "outward": "relates to"},
                                    "outwardIssue": {
                                        "key": "ALPHA-99",
                                        "fields": {"summary": "Same project link"}
                                    }
                                }
                            ]
                        }
                    }
                ],
                "issueErrors": []
            })))
            .mount(&server)
            .await;

        // Missing key fallback lookup returns 404.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/MISSING-9"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "errorMessages": ["Issue does not exist"]
            })))
            .mount(&server)
            .await;

        // Children of ALPHA-1 across two pages.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "parent in (\"ALPHA-1\") ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "101",
                        "key": "ALPHA-2",
                        "fields": {
                            "summary": "Design schema",
                            "project": {"key": "ALPHA"},
                            "issuetype": {"name": "Story", "subtask": false},
                            "status": {"name": "Done", "statusCategory": {"key": "done"}},
                            "assignee": {"displayName": "Bob", "accountId": "acc-2"},
                            "parent": {"id": "100", "key": "ALPHA-1"},
                            "customfield_10016": 5.0,
                            "issuelinks": [
                                {
                                    "id": "L-2",
                                    "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                                    "outwardIssue": {
                                        "key": "BETA-3",
                                        "fields": {
                                            "summary": "Update SDK",
                                            "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                                        }
                                    }
                                }
                            ]
                        }
                    },
                    {
                        "id": "102",
                        "key": "BETA-3",
                        "fields": {
                            "summary": "Update SDK",
                            "project": {"key": "BETA"},
                            "issuetype": {"name": "Task", "subtask": false},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                            "parent": {"id": "100", "key": "ALPHA-1"},
                            "customfield_10028": 3.5,
                            "issuelinks": [
                                {
                                    "id": "L-2",
                                    "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                                    "inwardIssue": {
                                        "key": "ALPHA-2",
                                        "fields": {"summary": "Design schema"}
                                    }
                                }
                            ]
                        }
                    },
                    {
                        "id": "103",
                        "key": "ALPHA-4",
                        "fields": {
                            "summary": "Wire login",
                            "project": {"key": "ALPHA"},
                            "issuetype": {"name": "Story", "subtask": false},
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "parent": {"id": "100", "key": "ALPHA-1"},
                            "customfield_10016": null,
                            "issuelinks": []
                        }
                    },
                    {
                        "id": "104",
                        "key": "ALPHA-5",
                        "fields": {
                            "summary": "Unclassified status",
                            "project": {"key": "ALPHA"},
                            "issuetype": {"name": "Task", "subtask": false},
                            "status": {"name": "Custom", "statusCategory": {"key": "undefined"}},
                            "parent": {"id": "100", "key": "ALPHA-1"},
                            "customfield_10016": 1.5,
                            "issuelinks": []
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["ALPHA-1".into(), "alpha-1".into(), "MISSING-9".into()]),
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(report.source, "keys");
        assert_eq!(
            report.points_fields,
            vec!["customfield_10016", "customfield_10028"]
        );
        assert_eq!(report.total_epics, 1);
        assert!(!report.has_more);
        assert_eq!(report.missing_keys, vec!["MISSING-9"]);
        assert_eq!(report.cross_project_dependency_count, 2);

        let epic = &report.epics[0];
        assert_eq!(epic.key, "ALPHA-1");
        assert_eq!(epic.parent.as_ref().unwrap().key, "INIT-1");
        assert_eq!(
            epic.parent.as_ref().unwrap().issue_type.as_deref(),
            Some("Initiative")
        );
        assert_eq!(epic.points, Some(21.0));
        assert_eq!(epic.progress.total, 4);
        assert_eq!(epic.progress.todo, 1);
        assert_eq!(epic.progress.in_progress, 1);
        assert_eq!(epic.progress.done, 1);
        assert_eq!(epic.progress.other, 1);
        assert_eq!(epic.progress.percent_done, 25.0);

        let pts = epic.progress.points.as_ref().unwrap();
        assert_eq!(pts.total, 10.0);
        assert_eq!(pts.done, 5.0);
        assert_eq!(pts.todo, 3.5);
        assert_eq!(pts.in_progress, 0.0);
        assert_eq!(pts.other, 1.5);
        assert_eq!(pts.percent_done, 50.0);
        assert_eq!(pts.estimated_issues, 3);
        assert_eq!(pts.unestimated_issues, 1);

        // Cross-project child flag
        assert!(!epic.children[0].cross_project);
        assert!(epic.children[1].cross_project);

        // Deduplicated cross-project links: L-1 (ALPHA-1 -> INFRA-9) and L-2 (ALPHA-2 -> BETA-3, outward preferred)
        assert_eq!(epic.cross_project_dependencies.len(), 2);
        assert_eq!(epic.cross_project_dependencies[0].link_id, "L-1");
        assert_eq!(epic.cross_project_dependencies[0].target_project, "INFRA");
        assert_eq!(epic.cross_project_dependencies[1].link_id, "L-2");
        assert_eq!(epic.cross_project_dependencies[1].direction, "outward");
        assert_eq!(epic.cross_project_dependencies[1].relationship, "blocks");
        assert_eq!(epic.cross_project_dependencies[1].target_key, "BETA-3");
    }

    #[tokio::test]
    async fn project_mode_handles_pagination_truncation_subtasks_and_explicit_points_field() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10001",
                "key": "PROJ",
                "name": "Project",
                "style": "next-gen",
                "issueTypes": [
                    {"id": "101", "name": "Initiative", "subtask": false, "hierarchyLevel": 2},
                    {"id": "102", "name": "Feature", "subtask": false, "hierarchyLevel": 1},
                    {"id": "103", "name": "Task", "subtask": false, "hierarchyLevel": 0}
                ]
            })))
            .mount(&server)
            .await;

        // First page of project epics hits limit=1 and returns nextPageToken.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "project = \"PROJ\" AND issuetype in (\"102\") ORDER BY created ASC",
                "maxResults": 1
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "200",
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Epic One",
                            "project": {"key": "PROJ"},
                            "issuetype": {"name": "Feature", "subtask": false},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                            "issuelinks": []
                        }
                    }
                ],
                "nextPageToken": "tok-more"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "count": 4 })))
            .mount(&server)
            .await;

        // Children of PROJ-1
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "parent in (\"PROJ-1\") ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "201",
                        "key": "PROJ-2",
                        "fields": {
                            "summary": "Child task",
                            "project": {"key": "PROJ"},
                            "issuetype": {"name": "Task", "subtask": false},
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "parent": {"id": "200", "key": "PROJ-1"},
                            "customfield_99999": 8,
                            "issuelinks": []
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        // Subtasks of PROJ-2
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "parent in (\"PROJ-2\") ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "202",
                        "key": "PROJ-3",
                        "fields": {
                            "summary": "Subtask A",
                            "project": {"key": "PROJ"},
                            "issuetype": {"name": "Sub-task", "subtask": true},
                            "status": {"name": "Done", "statusCategory": {"key": "done"}},
                            "parent": {"id": "201", "key": "PROJ-2"},
                            "customfield_99999": 2,
                            "issuelinks": [
                                {
                                    "id": "L-SUB",
                                    "type": {"name": "Depends", "inward": "depends on", "outward": "is depended on by"},
                                    "inwardIssue": {
                                        "key": "OPS-7",
                                        "fields": {
                                            "summary": "Open firewall",
                                            "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                                        }
                                    }
                                }
                            ]
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Project {
                    key: "PROJ".into(),
                    limit: 1,
                },
                &EpicProgressOptions {
                    include_subtasks: true,
                    points_field: Some("customfield_99999".into()),
                },
            )
            .await
            .unwrap();

        assert_eq!(report.source, "project PROJ");
        assert_eq!(report.points_fields, vec!["customfield_99999"]);
        assert_eq!(report.total_epics, 4);
        assert!(report.has_more);
        assert!(report.truncation_note().unwrap().contains("1 of 4 epics"));

        let epic = &report.epics[0];
        assert_eq!(epic.children.len(), 1);
        assert_eq!(epic.children[0].subtasks.len(), 1);
        assert_eq!(epic.children[0].subtasks[0].key, "PROJ-3");
        let sub_prog = epic.subtask_progress.as_ref().unwrap();
        assert_eq!(sub_prog.total, 1);
        assert_eq!(sub_prog.done, 1);
        assert_eq!(sub_prog.percent_done, 100.0);
        assert_eq!(sub_prog.points.as_ref().unwrap().done, 2.0);
        assert_eq!(epic.cross_project_dependencies.len(), 1);
        assert_eq!(epic.cross_project_dependencies[0].source_key, "PROJ-3");
        assert_eq!(
            epic.cross_project_dependencies[0].relationship,
            "depends on"
        );
        assert_eq!(epic.cross_project_dependencies[0].target_key, "OPS-7");
    }

    #[tokio::test]
    async fn board_mode_enriches_epics_and_falls_back_when_bulkfetch_omits_one() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/7/epic"))
            .and(query_param("done", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "total": 2,
                "values": [
                    {"id": 10, "key": "BRD-1", "name": "First", "summary": "First epic", "done": false},
                    {"id": 11, "key": "BRD-2", "name": "", "summary": "Fallback epic", "done": false}
                ]
            })))
            .mount(&server)
            .await;

        // No story points fields on this site -> points should be None.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "summary", "name": "Summary", "custom": false}
            ])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "10",
                        "key": "BRD-1",
                        "fields": {
                            "summary": "First epic",
                            "project": {"key": "BRD"},
                            "issuetype": {"name": "Epic", "subtask": false},
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "issuelinks": []
                        }
                    }
                ],
                "issueErrors": []
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/BRD-2"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({})))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "issues": [] })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Board {
                    board_id: 7,
                    done: Some(false),
                    limit: 50,
                },
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(report.source, "board 7");
        assert!(report.points_fields.is_empty());
        assert!(report.summary.points.is_none());
        assert_eq!(report.epics.len(), 2);
        assert_eq!(report.epics[0].key, "BRD-1");
        assert_eq!(report.epics[1].key, "BRD-2");
        assert_eq!(report.epics[1].summary, "Fallback epic");
        assert!(report.epics[0].progress.points.is_none());
    }

    #[tokio::test]
    async fn project_with_no_epic_issue_types_returns_empty_report() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/SIMPLE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1",
                "key": "SIMPLE",
                "name": "Simple",
                "issueTypes": [
                    {"id": "10", "name": "Task", "subtask": false, "hierarchyLevel": 0}
                ]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Project {
                    key: "SIMPLE".into(),
                    limit: 50,
                },
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(report.source, "project SIMPLE");
        assert!(report.epics.is_empty());
        assert_eq!(report.total_epics, 0);
        assert!(report.truncation_note().is_none());
    }

    #[tokio::test]
    async fn empty_board_returns_empty_report() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/epic"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": []
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Board {
                    board_id: 3,
                    done: None,
                    limit: 50,
                },
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(report.source, "board 3");
        assert!(report.epics.is_empty());
    }

    #[tokio::test]
    async fn invalid_inputs_are_refused_before_fetching_epics() {
        let server = MockServer::start().await;
        let client = cloud_client(&server);

        assert!(client
            .get_epic_hierarchy(&EpicTarget::Keys(vec![]), &EpicProgressOptions::default())
            .await
            .is_err());
        assert!(client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["  ".into()]),
                &EpicProgressOptions::default()
            )
            .await
            .is_err());
        assert!(client
            .get_epic_hierarchy(
                &EpicTarget::Project {
                    key: " ".into(),
                    limit: 50
                },
                &EpicProgressOptions::default()
            )
            .await
            .is_err());
        assert!(client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["PROJ-1".into()]),
                &EpicProgressOptions {
                    include_subtasks: false,
                    points_field: Some(" ".into())
                }
            )
            .await
            .is_err());
        assert!(client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["PROJ-1".into()]),
                &EpicProgressOptions {
                    include_subtasks: false,
                    points_field: Some("*all".into())
                }
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn child_pagination_follows_next_page_token_and_stops_on_repeat() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "10",
                        "key": "P-1",
                        "fields": {
                            "summary": "Epic",
                            "project": {"key": "P"},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        // Page 2 matches nextPageToken "tok-2" and repeats "tok-2" to test loop guard.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({ "nextPageToken": "tok-2" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "12",
                        "key": "P-3",
                        "fields": {
                            "summary": "Second child",
                            "project": {"key": "P"},
                            "status": {"name": "Done", "statusCategory": {"key": "done"}},
                            "parent": {"id": "10", "key": "P-1"}
                        }
                    }
                ],
                "nextPageToken": "tok-2"
            })))
            .mount(&server)
            .await;

        // Page 1 (no nextPageToken)
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "11",
                        "key": "P-2",
                        "fields": {
                            "summary": "First child",
                            "project": {"key": "P"},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                            "parent": {"id": "10", "key": "P-1"}
                        }
                    }
                ],
                "nextPageToken": "tok-2"
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["P-1".into()]),
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();

        let keys: Vec<&str> = report.epics[0]
            .children
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(keys, vec!["P-2", "P-3"]);
    }

    #[test]
    fn detect_story_points_prefers_project_scoped_and_style_match() {
        let fields = vec![
            JiraField {
                id: "customfield_10016".into(),
                name: "Story Points".into(),
                custom: true,
                schema_type: Some("number".into()),
                schema_custom: None,
                project_id: None,
            },
            JiraField {
                id: "customfield_10028".into(),
                name: "Story point estimate".into(),
                custom: true,
                schema_type: Some("number".into()),
                schema_custom: Some(STORY_POINTS_CUSTOM_SCHEMA.into()),
                project_id: None,
            },
            JiraField {
                id: "customfield_10050".into(),
                name: "Story point estimate".into(),
                custom: true,
                schema_type: Some("number".into()),
                schema_custom: Some(STORY_POINTS_CUSTOM_SCHEMA.into()),
                project_id: Some("99".into()),
            },
            JiraField {
                id: "customfield_10099".into(),
                name: "Story point estimate".into(),
                custom: true,
                schema_type: Some("number".into()),
                schema_custom: Some(STORY_POINTS_CUSTOM_SCHEMA.into()),
                project_id: Some("42".into()),
            },
        ];

        // Classic global: Story Points first, then jsw-story-points.
        assert_eq!(
            detect_story_points_fields(&fields, None, Some("classic")),
            vec![
                "customfield_10016",
                "customfield_10028",
                "customfield_10050",
                "customfield_10099"
            ]
        );
        // Team-managed project 42: project 42's scoped field first, project 99 skipped.
        assert_eq!(
            detect_story_points_fields(&fields, Some("42"), Some("next-gen")),
            vec![
                "customfield_10099",
                "customfield_10028",
                "customfield_10016"
            ]
        );
    }

    #[test]
    fn epic_type_detection_falls_back_to_name_when_hierarchy_level_absent() {
        let project = JiraProjectDetails {
            id: "1".into(),
            key: "P".into(),
            name: "P".into(),
            description: None,
            project_type: None,
            style: None,
            lead: None,
            issue_types: vec![
                crate::atlassian::jira_types::JiraIssueType {
                    id: "1".into(),
                    name: "Epic".into(),
                    subtask: false,
                    hierarchy_level: None,
                    description: None,
                },
                crate::atlassian::jira_types::JiraIssueType {
                    id: "2".into(),
                    name: "Task".into(),
                    subtask: false,
                    hierarchy_level: None,
                    description: None,
                },
            ],
        };
        assert_eq!(project_epic_type_ids(&project), vec!["1"]);
    }

    #[test]
    fn rounding_and_percentage_handle_zero_and_fp_noise() {
        assert_eq!(percent_done(0.0, 0.0), 0.0);
        assert_eq!(percent_done(1.0, 3.0), 33.3);
        assert_eq!(percent_done(0.0, 5.0), 0.0);
        assert_eq!(round_points(0.1 + 0.2), 0.3);
        assert_eq!(round_points(-0.0), 0.0);
    }

    #[test]
    fn link_extraction_and_dedup_cover_edge_cases() {
        // Empty source project returns no links.
        assert!(extract_cross_project_links("NOHYPHEN", "", vec![]).is_empty());

        let raw = vec![
            // Neither inward nor outward -> skipped.
            RawIssueLink {
                id: "L-EMPTY".into(),
                link_type: RawLinkType {
                    name: "Relates".into(),
                    inward: None,
                    outward: None,
                },
                outward_issue: None,
                inward_issue: None,
            },
            // Inward with no fields and no inward label -> falls back to type name & key prefix.
            RawIssueLink {
                id: "L-1".into(),
                link_type: RawLinkType {
                    name: "Blocks".into(),
                    inward: None,
                    outward: None,
                },
                outward_issue: None,
                inward_issue: Some(RawLinkedIssue {
                    key: "BETA-1".into(),
                    fields: None,
                }),
            },
            // Outward with same ID replaces inward in deduplicate_epic_dependencies.
            RawIssueLink {
                id: "L-1".into(),
                link_type: RawLinkType {
                    name: "Blocks".into(),
                    inward: None,
                    outward: Some("blocks".into()),
                },
                outward_issue: Some(RawLinkedIssue {
                    key: "BETA-1".into(),
                    fields: Some(RawLinkedIssueFields {
                        summary: Some("Target".into()),
                        status: None,
                        project: Some(RawProject {
                            key: Some("BETA".into()),
                        }),
                    }),
                }),
                inward_issue: None,
            },
            // Empty link ID is preserved without colliding.
            RawIssueLink {
                id: String::new(),
                link_type: RawLinkType {
                    name: "Relates".into(),
                    inward: Some(String::new()),
                    outward: Some(String::new()),
                },
                outward_issue: Some(RawLinkedIssue {
                    key: "GAMMA-2".into(),
                    fields: None,
                }),
                inward_issue: None,
            },
        ];
        let deps = extract_cross_project_links("ALPHA-1", "ALPHA", raw);
        assert_eq!(deps.len(), 3);
        let deduped = deduplicate_epic_dependencies(deps);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].link_id, "L-1");
        assert_eq!(deduped[0].direction, "outward");
        assert_eq!(deduped[0].relationship, "blocks");
        assert_eq!(deduped[1].link_id, "");
        assert_eq!(deduped[1].relationship, "Relates");

        let item = EpicHierarchyItem {
            key: "ALPHA-1".into(),
            summary: "E".into(),
            project: "ALPHA".into(),
            issue_type: None,
            status: None,
            status_category: None,
            assignee: None,
            assignee_account_id: None,
            parent: None,
            points: None,
            progress: EpicProgress::default(),
            subtask_progress: None,
            children: vec![],
            cross_project_dependencies: deduped,
        };
        assert_eq!(unique_dependency_count(&[item]), 2);
    }

    #[tokio::test]
    async fn all_missing_keys_returns_empty_report_and_moved_key_is_preserved() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [],
                "issueErrors": []
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/NOPE-1"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({})))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Keys(vec!["NOPE-1".into()]),
                &EpicProgressOptions::default(),
            )
            .await
            .unwrap();
        assert!(report.epics.is_empty());
        assert_eq!(report.missing_keys, vec!["NOPE-1"]);

        // Now verify moved-key ordering & parent-ID-only child grouping & approximate_count error fallback.
        let env = JiraIssueEnvelope {
            id: "900".into(),
            key: "NEW-1".into(),
            fields: serde_json::from_value(json!({
                "summary": "Moved epic",
                "parent": {"id": "77"}
            }))
            .unwrap(),
            names: std::collections::BTreeMap::new(),
        };
        let ordered = order_bulk_epics(&["OLD-1".into()], vec![env], &[]);
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].key, "NEW-1");
        assert_eq!(ordered[0].parent_id.as_deref(), Some("77"));
        assert!(ordered[0].parent.is_none());
    }

    #[tokio::test]
    async fn project_mode_handles_approximate_count_error_parent_id_grouping_and_named_points() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_fields_json()))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10",
                "key": "PROJ",
                "name": "Proj",
                "issueTypes": [
                    {"id": "100", "name": "Epic", "subtask": false, "hierarchyLevel": 1}
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "project = \"PROJ\" AND issuetype in (\"100\") ORDER BY created ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "500",
                        "key": "PROJ-1",
                        "fields": {"summary": "Epic"}
                    }
                ],
                "nextPageToken": "more-epics"
            })))
            .mount(&server)
            .await;

        // approximate-count fails -> falls back to returned count (1)
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        // Child has parent with id only (no key) -> grouped via epic_key_by_id
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "parent in (\"PROJ-1\") ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "",
                        "key": "PROJ-2",
                        "fields": {
                            "summary": "ID-linked child",
                            "parent": {"id": "500"},
                            "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                            "customfield_10016": 3
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        // Subtask query returns empty -> subtask_progress stays None
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({
                "jql": "parent in (\"PROJ-2\") ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": []
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let report = client
            .get_epic_hierarchy(
                &EpicTarget::Project {
                    key: "PROJ".into(),
                    limit: 1,
                },
                &EpicProgressOptions {
                    include_subtasks: true,
                    points_field: Some("Story Points".into()),
                },
            )
            .await
            .unwrap();

        assert_eq!(report.total_epics, 1);
        assert!(report.has_more);
        assert_eq!(report.points_fields, vec!["customfield_10016"]);
        assert_eq!(report.epics[0].children.len(), 1);
        assert_eq!(report.epics[0].children[0].key, "PROJ-2");
        assert!(report.epics[0].subtask_progress.is_none());
    }

    #[tokio::test]
    async fn fetch_children_chunks_over_fifty_parents() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": []
            })))
            .expect(2)
            .mount(&server)
            .await;

        let client = cloud_client(&server);
        let parents: Vec<String> = (1..=51).map(|i| format!("P-{i}")).collect();
        let children = client
            .fetch_children_for_parents(&parents, &requested_fields(&[]))
            .await
            .unwrap();
        assert!(children.is_empty());
    }
}
