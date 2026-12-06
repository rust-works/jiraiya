//! JIRA Cloud project version related work and JFM release notes generation.
//!
//! Fetches a version's metadata (`GET /rest/api/3/version/{id}`), its issues
//! (`POST /rest/api/3/search/jql` with `fixVersion = <id>`), and its related
//! work links (`GET /rest/api/3/version/{id}/relatedwork`), then groups the
//! issues and renders JFM markdown suitable for reading, saving, or piping into
//! `jiraiya confluence create`.
//!
//! Server and Data Center do not serve `/version/{id}/relatedwork` and are
//! refused upfront on Jira Cloud-only endpoints.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{JiraIssue, JiraProjectVersionEntry};
use crate::atlassian::query_literal::jql_literal;
use crate::atlassian::request_url::path_segment;

/// Feature label used when refusing Server/Data Center on related work reads.
const RELATED_WORK_FEATURE: &str = "Listing Jira version related work";

/// Feature label used when refusing Server/Data Center on release notes.
const RELEASE_NOTES_FEATURE: &str = "Generating Jira version release notes";

/// One related work item linked to a JIRA Cloud project version
/// (`GET /rest/api/3/version/{id}/relatedwork`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraVersionRelatedWork {
    /// Unique identifier of the related work entry; absent for Jira's native
    /// release note item, where Jira returns `null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_work_id: Option<String>,
    /// Category label (e.g., `"Documentation"`, `"Design"`, `"Communication"`).
    pub category: String,
    /// Display title of the related work item, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Target URL for the related work item, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Numeric Jira issue ID when the related work entry links an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_id: Option<u64>,
}

/// Wire shape of an item in `GET /rest/api/3/version/{id}/relatedwork`.
#[derive(Deserialize)]
struct JiraVersionRelatedWorkEntry {
    #[serde(rename = "relatedWorkId", default)]
    related_work_id: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(rename = "issueId", default)]
    issue_id: Option<u64>,
}

/// Collection wrapper returned by [`AtlassianClient::get_version_related_work`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraVersionRelatedWorkList {
    /// Version ID the related work belongs to.
    pub version_id: String,
    /// Related work items linked to the version.
    pub items: Vec<JiraVersionRelatedWork>,
    /// Number of related work items returned.
    pub total: u32,
}

/// How issues are grouped in generated release notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseNotesGroupBy {
    /// Group issues by issue type (e.g., Bug, Story, Task).
    #[default]
    Type,
    /// Group issues by status (e.g., Done, In Progress).
    Status,
    /// Group issues by priority (e.g., High, Medium, Low).
    Priority,
    /// List all issues together under a single `Issues` heading.
    None,
}

impl ReleaseNotesGroupBy {
    /// Parses a grouping name (`type`, `status`, `priority`, `none`), ignoring
    /// surrounding whitespace and ASCII case.
    ///
    /// # Errors
    ///
    /// Returns an error naming the accepted values when `value` is unknown.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "type" | "issue_type" | "issue-type" => Ok(Self::Type),
            "status" => Ok(Self::Status),
            "priority" => Ok(Self::Priority),
            "none" => Ok(Self::None),
            other => bail!(
                "Invalid group_by {other:?}: expected one of `type`, `status`, `priority`, or `none`"
            ),
        }
    }

    /// Fallback heading used when an issue lacks the grouped field.
    fn fallback_heading(self) -> &'static str {
        match self {
            Self::Type => "Other",
            Self::Status => "No status",
            Self::Priority => "No priority",
            Self::None => "Issues",
        }
    }
}

/// Output format for CLI release notes rendering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ReleaseNotesFormat {
    /// JFM markdown ready to read, save, or pipe into `confluence create`.
    #[default]
    Jfm,
    /// Structured YAML containing version metadata, grouped issues, related
    /// work, and the rendered JFM markdown.
    Yaml,
    /// Structured JSON containing version metadata, grouped issues, related
    /// work, and the rendered JFM markdown.
    Json,
}

/// Options controlling [`AtlassianClient::get_version_release_notes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseNotesOptions {
    /// How to group issues into sections.
    pub group_by: ReleaseNotesGroupBy,
    /// Include only issues with a resolution set (`resolution IS NOT EMPTY`).
    pub resolved_only: bool,
    /// Whether to fetch and include related work links.
    pub include_related_work: bool,
    /// Maximum number of issues to fetch (`0` for all matching issues).
    pub limit: u32,
}

impl Default for ReleaseNotesOptions {
    fn default() -> Self {
        Self {
            group_by: ReleaseNotesGroupBy::Type,
            resolved_only: false,
            include_related_work: true,
            limit: 0,
        }
    }
}

/// Version metadata embedded in [`JiraVersionReleaseNotes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseNotesVersion {
    /// Version ID.
    pub id: String,
    /// Version name (e.g., `"1.0.0"`).
    pub name: String,
    /// Version description, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Numeric ID of the owning project, when Jira reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<u64>,
    /// Whether the version is released.
    pub released: bool,
    /// Whether the version is archived.
    pub archived: bool,
    /// Whether Jira considers the unreleased version overdue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overdue: Option<bool>,
    /// Start date (`YYYY-MM-DD`), when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    /// Release date (`YYYY-MM-DD`), when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
}

/// One issue entry included in a release notes group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseNotesIssue {
    /// Issue key (e.g., `"PROJ-123"`).
    pub key: String,
    /// Issue summary.
    pub summary: String,
    /// Web browse URL on the configured Jira site, when buildable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Issue type name (e.g., `"Bug"`, `"Story"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Issue status name (e.g., `"Done"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Issue priority name (e.g., `"High"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// Assignee display name, when assigned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
}

/// A named section of issues in [`JiraVersionReleaseNotes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseNotesGroup {
    /// Section heading (e.g., `"Bug"`, `"Story"`, `"Issues"`).
    pub name: String,
    /// Issues belonging to this section, in key order.
    pub issues: Vec<ReleaseNotesIssue>,
}

/// Complete release notes payload returned by
/// [`AtlassianClient::get_version_release_notes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraVersionReleaseNotes {
    /// Metadata of the version.
    pub version: ReleaseNotesVersion,
    /// JQL query used to fetch the version's issues.
    pub jql: String,
    /// Grouping applied to [`Self::groups`].
    pub group_by: ReleaseNotesGroupBy,
    /// Number of issues included in [`Self::groups`].
    pub issue_count: u32,
    /// Total matching issues reported by Jira (approximate when truncated).
    pub total_issues: u32,
    /// Whether `limit` cut the issue list short.
    pub has_more: bool,
    /// Issues grouped according to [`Self::group_by`].
    pub groups: Vec<ReleaseNotesGroup>,
    /// Related work linked to the version (empty when skipped or none exist).
    pub related_work: Vec<JiraVersionRelatedWork>,
    /// Rendered JFM markdown release notes.
    pub markdown: String,
}

/// Builds the JQL query for issues whose `fixVersion` matches `version_id`.
///
/// Numeric IDs are written unquoted (`fixVersion = 10000`) so they never
/// collide with same-named versions in other projects; non-numeric IDs are
/// quoted as JQL string literals.
#[must_use]
pub fn release_notes_jql(version_id: &str, resolved_only: bool) -> String {
    let trimmed = version_id.trim();
    let version_expr = if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.to_string()
    } else {
        jql_literal(trimmed)
    };
    if resolved_only {
        format!("fixVersion = {version_expr} AND resolution IS NOT EMPTY ORDER BY key ASC")
    } else {
        format!("fixVersion = {version_expr} ORDER BY key ASC")
    }
}

/// Groups issues according to `group_by` and builds [`ReleaseNotesGroup`]
/// sections in deterministic order.
///
/// Named groups are sorted case-insensitively (tie-broken by exact spelling),
/// with any uncategorized group placed last.
#[must_use]
pub fn group_release_issues(
    issues: Vec<JiraIssue>,
    instance_url: &str,
    group_by: ReleaseNotesGroupBy,
) -> Vec<ReleaseNotesGroup> {
    if issues.is_empty() {
        return Vec::new();
    }

    let to_entry = |issue: JiraIssue| ReleaseNotesIssue {
        url: issue_browse_url(instance_url, &issue.key),
        key: issue.key,
        summary: issue.summary,
        issue_type: non_blank(issue.issue_type),
        status: non_blank(issue.status),
        priority: non_blank(issue.priority),
        assignee: non_blank(issue.assignee),
    };

    if group_by == ReleaseNotesGroupBy::None {
        return vec![ReleaseNotesGroup {
            name: group_by.fallback_heading().to_string(),
            issues: issues.into_iter().map(to_entry).collect(),
        }];
    }

    let mut named: BTreeMap<(String, String), Vec<ReleaseNotesIssue>> = BTreeMap::new();
    let mut fallback: Vec<ReleaseNotesIssue> = Vec::new();

    for issue in issues {
        let entry = to_entry(issue);
        let label = match group_by {
            ReleaseNotesGroupBy::Type => entry.issue_type.as_deref(),
            ReleaseNotesGroupBy::Status => entry.status.as_deref(),
            ReleaseNotesGroupBy::Priority => entry.priority.as_deref(),
            ReleaseNotesGroupBy::None => None, // patchcov: coverage ignore-line reason="early return handles ReleaseNotesGroupBy::None above"
        };
        if let Some(name) = label {
            let key = (name.to_ascii_lowercase(), name.to_string());
            named.entry(key).or_default().push(entry);
        } else {
            fallback.push(entry);
        }
    }

    let mut groups: Vec<ReleaseNotesGroup> = named
        .into_iter()
        .map(|((_, name), group_issues)| ReleaseNotesGroup {
            name,
            issues: group_issues,
        })
        .collect();

    if !fallback.is_empty() {
        groups.push(ReleaseNotesGroup {
            name: group_by.fallback_heading().to_string(),
            issues: fallback,
        });
    }

    groups
}

/// Renders structured release notes as frontmatter-free JFM markdown suitable
/// for viewing, saving, or piping into `jiraiya confluence create`.
#[must_use]
pub fn render_release_notes_markdown(
    version: &ReleaseNotesVersion,
    group_by: ReleaseNotesGroupBy,
    issue_count: u32,
    total_issues: u32,
    has_more: bool,
    groups: &[ReleaseNotesGroup],
    related_work: &[JiraVersionRelatedWork],
) -> String {
    let mut out = String::new();
    let title = single_line(&version.name);
    let _ = writeln!(out, "# Release notes: {title}");

    if let Some(desc) = version
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = desc.replace("\r\n", "\n").replace('\r', "\n");
        out.push('\n');
        out.push_str(&normalized);
        out.push('\n');
    }

    out.push('\n');
    let _ = writeln!(out, "- **Status:** {}", version_status_label(version));
    if let Some(start) = version
        .start_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "- **Start date:** {}", single_line(start));
    }
    if let Some(release) = version
        .release_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "- **Release date:** {}", single_line(release));
    }
    if has_more && total_issues > issue_count {
        let _ = writeln!(
            out,
            "- **Issues:** {issue_count} of {total_issues} (truncated)"
        );
    } else if has_more {
        let _ = writeln!(out, "- **Issues:** {issue_count} (more match)");
    } else {
        let _ = writeln!(out, "- **Issues:** {issue_count}");
    }

    if groups.is_empty() {
        out.push_str("\n## Issues\n\nNo issues found for this version.\n");
    } else {
        for group in groups {
            let _ = writeln!(out, "\n## {}\n", single_line(&group.name));
            for issue in &group.issues {
                write_issue_bullet(&mut out, issue, group_by);
            }
        }
    }

    if !related_work.is_empty() {
        out.push_str("\n## Related work\n\n");
        for item in related_work {
            write_related_work_bullet(&mut out, item);
        }
    }

    if has_more {
        out.push('\n');
        if total_issues > issue_count {
            let _ = writeln!(
                out,
                "*Showing {issue_count} of {total_issues} issues. Raise `--limit` (or pass `0` for all) to include every issue.*"
            );
        } else {
            let _ = writeln!(
                out,
                "*Showing the first {issue_count} issues; more match. Raise `--limit` (or pass `0` for all) to include every issue.*"
            );
        }
    }

    out
}

/// Formats one version's release/archive/overdue state for the metadata block.
fn version_status_label(version: &ReleaseNotesVersion) -> String {
    let base = if version.released {
        "Released"
    } else {
        "Unreleased"
    };
    let mut qualifiers = Vec::new();
    if version.archived {
        qualifiers.push("archived");
    }
    if !version.released && version.overdue == Some(true) {
        qualifiers.push("overdue");
    }
    if qualifiers.is_empty() {
        base.to_string()
    } else {
        format!("{base} ({})", qualifiers.join(", "))
    }
}

/// Renders one issue bullet line into `out`.
fn write_issue_bullet(out: &mut String, issue: &ReleaseNotesIssue, group_by: ReleaseNotesGroupBy) {
    let key = single_line(&issue.key);
    let summary = escape_trailing_backslash(&single_line(&issue.summary));
    let key_part = match issue.url.as_deref().and_then(markdown_safe_http_url) {
        Some(url) => format!("[{}]({url})", escape_link_label(&key)),
        None => key,
    };
    let status_suffix = if group_by != ReleaseNotesGroupBy::Status {
        issue
            .status
            .as_deref()
            .map(single_line)
            .filter(|s| !s.is_empty())
            .map(|status| format!(" *({status})*"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let _ = writeln!(out, "- {key_part} — {summary}{status_suffix}");
}

/// Renders one related work bullet line into `out`.
fn write_related_work_bullet(out: &mut String, item: &JiraVersionRelatedWork) {
    let category = single_line(&item.category);
    let title = item
        .title
        .as_deref()
        .map(single_line)
        .filter(|s| !s.is_empty());
    let raw_url = item.url.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let body = match (title, raw_url) {
        (Some(title), Some(url)) => match markdown_safe_http_url(url) {
            Some(safe) => format!("[{}]({safe})", escape_link_label(&title)),
            None => format!(
                "{} (`{}`)",
                escape_trailing_backslash(&title),
                single_line(url)
            ),
        },
        (None, Some(url)) => match markdown_safe_http_url(url) {
            Some(safe) => format!("[{}]({safe})", escape_link_label(&single_line(url))),
            None => format!("`{}`", single_line(url)),
        },
        (Some(title), None) => {
            let escaped = escape_trailing_backslash(&title);
            match item.issue_id {
                Some(id) => format!("{escaped} (issue #{id})"),
                None => escaped,
            }
        }
        (None, None) => {
            if let Some(id) = item.issue_id {
                format!("Issue #{id}")
            } else if let Some(id) = item
                .related_work_id
                .as_deref()
                .map(single_line)
                .filter(|s| !s.is_empty())
            {
                escape_trailing_backslash(&id)
            } else {
                "Untitled".to_string()
            }
        }
    };

    if category.is_empty() {
        let _ = writeln!(out, "- {body}");
    } else {
        let _ = writeln!(out, "- **{category}:** {body}");
    }
}

/// Builds `{instance_url}/browse/{key}` when both parts form a valid HTTP(S) URL.
fn issue_browse_url(instance_url: &str, key: &str) -> Option<String> {
    let base = instance_url.trim_end_matches('/');
    if !(base.starts_with("https://") || base.starts_with("http://")) {
        return None;
    }
    let segment = path_segment("issue key", key.trim()).ok()?;
    Some(format!("{base}/browse/{segment}"))
}

/// Returns `Some(encoded)` when `url` is an `http://` or `https://` URL,
/// percent-encoding characters that would break a Markdown link destination.
fn markdown_safe_http_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return None;
    }
    let mut safe = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            ' ' => safe.push_str("%20"),
            '(' => safe.push_str("%28"),
            ')' => safe.push_str("%29"),
            '<' => safe.push_str("%3C"),
            '>' => safe.push_str("%3E"),
            c if c.is_control() => return None,
            c => safe.push(c),
        }
    }
    Some(safe)
}

/// Collapses internal whitespace runs (including newlines and tabs) into single
/// spaces and trims leading/trailing whitespace.
fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Escapes characters that close or nest a Markdown link label (`[label](url)`).
fn escape_link_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Prevents a trailing lone backslash from turning a bullet line into a
/// Markdown hard line break.
fn escape_trailing_backslash(text: &str) -> String {
    let trailing = text.chars().rev().take_while(|&c| c == '\\').count();
    if trailing % 2 == 1 {
        format!("{text}\\")
    } else {
        text.to_string()
    }
}

/// Normalizes an optional string, turning blank values into `None`.
fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

impl AtlassianClient {
    /// Lists related work items linked to a JIRA Cloud project version
    /// (`GET /rest/api/3/version/{id}/relatedwork`).
    ///
    /// Refused on Jira Server/Data Center before sending any request.
    pub async fn get_version_related_work(
        &self,
        version_id: &str,
    ) -> Result<JiraVersionRelatedWorkList> {
        self.require_jira_cloud(RELATED_WORK_FEATURE, ServerDcGap::CloudOnly)?;
        let version_id = version_id.trim();
        let segment = path_segment("version ID", version_id)?;
        let url = self.jira_api_url(&format!("version/{segment}/relatedwork"));

        let response = self.get_json(&url).await?;
        let entries: Vec<JiraVersionRelatedWorkEntry> = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse version related work response",
        )
        .await?;

        let items: Vec<JiraVersionRelatedWork> = entries
            .into_iter()
            .map(|entry| JiraVersionRelatedWork {
                related_work_id: non_blank(entry.related_work_id),
                category: non_blank(entry.category).unwrap_or_default(),
                title: non_blank(entry.title),
                url: non_blank(entry.url),
                issue_id: entry.issue_id,
            })
            .collect();
        let total = items.len() as u32;

        Ok(JiraVersionRelatedWorkList {
            version_id: version_id.to_string(),
            items,
            total,
        })
    }

    /// Generates structured and JFM release notes for a JIRA Cloud project
    /// version by combining `GET /rest/api/3/version/{id}`,
    /// `POST /rest/api/3/search/jql`, and (when `options.include_related_work`
    /// is true) `GET /rest/api/3/version/{id}/relatedwork`.
    ///
    /// Reads the version first so a missing version ID fails with a clear 404
    /// before searching issues; the issue search and related work read then run
    /// concurrently. Refused on Jira Server/Data Center before sending any
    /// request.
    pub async fn get_version_release_notes(
        &self,
        version_id: &str,
        options: ReleaseNotesOptions,
    ) -> Result<JiraVersionReleaseNotes> {
        self.require_jira_cloud(RELEASE_NOTES_FEATURE, ServerDcGap::CloudOnly)?;
        let version_id = version_id.trim();
        let segment = path_segment("version ID", version_id)?;
        let version_url = self.jira_api_url(&format!("version/{segment}"));

        let version_resp = self.get_json(&version_url).await?;
        let entry: JiraProjectVersionEntry = Self::parse_json(
            Self::ensure_success(version_resp).await?,
            "Failed to parse version response",
        )
        .await?;

        let version = ReleaseNotesVersion {
            id: entry.id,
            name: entry.name,
            description: non_blank(entry.description),
            project_id: entry.project_id,
            released: entry.released,
            archived: entry.archived,
            overdue: entry.overdue,
            start_date: non_blank(entry.start_date),
            release_date: non_blank(entry.release_date),
        };

        let jql = release_notes_jql(&version.id, options.resolved_only);

        let (search_result, related_work) =
            tokio::try_join!(self.search_issues(&jql, options.limit, &[]), async {
                if options.include_related_work {
                    self.get_version_related_work(&version.id)
                        .await
                        .map(|list| list.items)
                } else {
                    Ok(Vec::new())
                }
            })?;

        let issue_count = search_result.issues.len() as u32;
        let total_issues = search_result.total;
        let has_more = search_result.has_more;
        let groups =
            group_release_issues(search_result.issues, self.instance_url(), options.group_by);
        let markdown = render_release_notes_markdown(
            &version,
            options.group_by,
            issue_count,
            total_issues,
            has_more,
            &groups,
            &related_work,
        );

        Ok(JiraVersionReleaseNotes {
            version,
            jql,
            group_by: options.group_by,
            issue_count,
            total_issues,
            has_more,
            groups,
            related_work,
            markdown,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::markdown_to_validated_adf;

    fn cloud_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@example.com", "token").unwrap()
    }

    fn server_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base_url,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        )
        .unwrap()
    }

    fn sample_issue(
        key: &str,
        summary: &str,
        issue_type: Option<&str>,
        status: Option<&str>,
        priority: Option<&str>,
    ) -> JiraIssue {
        JiraIssue {
            key: key.to_string(),
            summary: summary.to_string(),
            description_adf: None,
            status: status.map(str::to_string),
            issue_type: issue_type.map(str::to_string),
            assignee: Some("Alex".to_string()),
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: priority.map(str::to_string),
            labels: Vec::new(),
            parent: None,
            custom_fields: Vec::new(),
        }
    }

    #[test]
    fn group_by_parse_accepts_known_values_and_rejects_unknown() {
        assert_eq!(
            ReleaseNotesGroupBy::parse("type").unwrap(),
            ReleaseNotesGroupBy::Type
        );
        assert_eq!(
            ReleaseNotesGroupBy::parse("ISSUE_TYPE").unwrap(),
            ReleaseNotesGroupBy::Type
        );
        assert_eq!(
            ReleaseNotesGroupBy::parse(" issue-type ").unwrap(),
            ReleaseNotesGroupBy::Type
        );
        assert_eq!(
            ReleaseNotesGroupBy::parse("status").unwrap(),
            ReleaseNotesGroupBy::Status
        );
        assert_eq!(
            ReleaseNotesGroupBy::parse("Priority").unwrap(),
            ReleaseNotesGroupBy::Priority
        );
        assert_eq!(
            ReleaseNotesGroupBy::parse("none").unwrap(),
            ReleaseNotesGroupBy::None
        );

        let err = ReleaseNotesGroupBy::parse("epic").unwrap_err().to_string();
        assert!(err.contains("Invalid group_by"), "{err}");
        assert!(err.contains("type"), "{err}");
    }

    #[test]
    fn release_notes_jql_quotes_only_non_numeric_ids() {
        assert_eq!(
            release_notes_jql("10000", false),
            "fixVersion = 10000 ORDER BY key ASC"
        );
        assert_eq!(
            release_notes_jql(" 10000 ", true),
            "fixVersion = 10000 AND resolution IS NOT EMPTY ORDER BY key ASC"
        );
        assert_eq!(
            release_notes_jql("v1.0 \"rc\"", false),
            r#"fixVersion = "v1.0 \"rc\"" ORDER BY key ASC"#
        );
    }

    #[test]
    fn group_release_issues_handles_every_grouping_and_missing_values() {
        assert!(group_release_issues(
            Vec::new(),
            "https://example.atlassian.net",
            ReleaseNotesGroupBy::Type
        )
        .is_empty());

        let issues = vec![
            sample_issue(
                "PROJ-1",
                "Story one",
                Some("Story"),
                Some("Done"),
                Some("High"),
            ),
            sample_issue("PROJ-2", "Bug one", Some("bug"), Some("In Progress"), None),
            sample_issue("PROJ-3", "Untyped", None, None, Some("Low")),
        ];

        // By type: alphabetical case-insensitive, fallback "Other" last.
        let by_type = group_release_issues(
            issues.clone(),
            "https://example.atlassian.net",
            ReleaseNotesGroupBy::Type,
        );
        let names: Vec<&str> = by_type.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["bug", "Story", "Other"]);
        assert_eq!(
            by_type[0].issues[0].url.as_deref(),
            Some("https://example.atlassian.net/browse/PROJ-2")
        );

        // By status: fallback "No status" last.
        let by_status = group_release_issues(
            issues.clone(),
            "https://example.atlassian.net",
            ReleaseNotesGroupBy::Status,
        );
        let names: Vec<&str> = by_status.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Done", "In Progress", "No status"]);

        // By priority: fallback "No priority" last.
        let by_priority = group_release_issues(
            issues.clone(),
            "https://example.atlassian.net",
            ReleaseNotesGroupBy::Priority,
        );
        let names: Vec<&str> = by_priority.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["High", "Low", "No priority"]);

        // Flat ("none"): single "Issues" group preserving order.
        let flat = group_release_issues(issues, "not-a-url", ReleaseNotesGroupBy::None);
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].name, "Issues");
        assert_eq!(flat[0].issues.len(), 3);
        assert!(flat[0].issues[0].url.is_none());
    }

    #[test]
    fn render_markdown_handles_all_sections_edge_cases_and_validates_as_adf() {
        let version = ReleaseNotesVersion {
            id: "10000".to_string(),
            name: "1.0.0\nBeta".to_string(),
            description: Some("First release.\r\nWith notes.".to_string()),
            project_id: Some(10001),
            released: false,
            archived: true,
            overdue: Some(true),
            start_date: Some("2026-01-01".to_string()),
            release_date: Some("2026-02-01".to_string()),
        };
        let groups = vec![ReleaseNotesGroup {
            name: "Bug".to_string(),
            issues: vec![
                ReleaseNotesIssue {
                    key: "PROJ-1".to_string(),
                    summary: "Fix [auth] timeout\non login\\".to_string(),
                    url: Some("https://example.atlassian.net/browse/PROJ-1".to_string()),
                    issue_type: Some("Bug".to_string()),
                    status: Some("Done".to_string()),
                    priority: Some("High".to_string()),
                    assignee: None,
                },
                ReleaseNotesIssue {
                    key: "PROJ-2".to_string(),
                    summary: "Plain issue without link".to_string(),
                    url: None,
                    issue_type: Some("Bug".to_string()),
                    status: None,
                    priority: None,
                    assignee: None,
                },
            ],
        }];
        let related = vec![
            JiraVersionRelatedWork {
                related_work_id: Some("rw-1".to_string()),
                category: "Documentation".to_string(),
                title: Some("Release [Plan]".to_string()),
                url: Some("https://example.atlassian.net/wiki/page (1)".to_string()),
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-2".to_string()),
                category: "Design".to_string(),
                title: None,
                url: Some("https://example.com/design<v1>".to_string()),
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-3".to_string()),
                category: "External".to_string(),
                title: Some("Custom scheme".to_string()),
                url: Some("ftp://files.example/spec".to_string()),
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-4".to_string()),
                category: String::new(),
                title: None,
                url: Some("javascript:alert(1)".to_string()),
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-5".to_string()),
                category: "Issue".to_string(),
                title: Some("Release tracker".to_string()),
                url: None,
                issue_id: Some(10042),
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-6".to_string()),
                category: "Issue".to_string(),
                title: Some("Title only".to_string()),
                url: None,
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-7".to_string()),
                category: "Issue".to_string(),
                title: None,
                url: None,
                issue_id: Some(10043),
            },
            JiraVersionRelatedWork {
                related_work_id: Some("rw-8".to_string()),
                category: "Other".to_string(),
                title: None,
                url: None,
                issue_id: None,
            },
            JiraVersionRelatedWork {
                related_work_id: None,
                category: String::new(),
                title: None,
                url: None,
                issue_id: None,
            },
        ];

        let md = render_release_notes_markdown(
            &version,
            ReleaseNotesGroupBy::Type,
            2,
            5,
            true,
            &groups,
            &related,
        );

        assert!(md.starts_with("# Release notes: 1.0.0 Beta\n"), "{md}");
        assert!(md.contains("First release.\nWith notes."), "{md}");
        assert!(
            md.contains("- **Status:** Unreleased (archived, overdue)"),
            "{md}"
        );
        assert!(md.contains("- **Start date:** 2026-01-01"), "{md}");
        assert!(md.contains("- **Release date:** 2026-02-01"), "{md}");
        assert!(md.contains("- **Issues:** 2 of 5 (truncated)"), "{md}");
        assert!(
            md.contains("- [PROJ-1](https://example.atlassian.net/browse/PROJ-1) — Fix [auth] timeout on login\\\\ *(Done)*"),
            "{md}"
        );
        assert!(md.contains("- PROJ-2 — Plain issue without link\n"), "{md}");
        assert!(
            md.contains("- **Documentation:** [Release \\[Plan\\]](https://example.atlassian.net/wiki/page%20%281%29)"),
            "{md}"
        );
        assert!(
            md.contains("- **Design:** [https://example.com/design<v1>](https://example.com/design%3Cv1%3E)"),
            "{md}"
        );
        assert!(
            md.contains("- **External:** Custom scheme (`ftp://files.example/spec`)"),
            "{md}"
        );
        assert!(md.contains("- `javascript:alert(1)`"), "{md}");
        assert!(
            md.contains("- **Issue:** Release tracker (issue #10042)"),
            "{md}"
        );
        assert!(md.contains("- **Issue:** Title only\n"), "{md}");
        assert!(md.contains("- **Issue:** Issue #10043\n"), "{md}");
        assert!(md.contains("- **Other:** rw-8\n"), "{md}");
        assert!(md.contains("- Untitled\n"), "{md}");
        assert!(md.contains("Showing 2 of 5 issues."), "{md}");

        // Must convert cleanly to schema-valid ADF for `confluence create`.
        markdown_to_validated_adf(&md).expect("release notes JFM must validate as ADF");
    }

    #[test]
    fn render_markdown_empty_released_version_and_unknown_total_truncation() {
        let version = ReleaseNotesVersion {
            id: "10001".to_string(),
            name: "2.0.0".to_string(),
            description: None,
            project_id: None,
            released: true,
            archived: false,
            overdue: None,
            start_date: None,
            release_date: None,
        };
        let empty = render_release_notes_markdown(
            &version,
            ReleaseNotesGroupBy::Status,
            0,
            0,
            false,
            &[],
            &[],
        );
        assert!(empty.contains("- **Status:** Released\n"), "{empty}");
        assert!(
            empty.contains("No issues found for this version."),
            "{empty}"
        );
        assert!(!empty.contains("## Related work"), "{empty}");
        markdown_to_validated_adf(&empty).expect("empty release notes JFM must validate as ADF");

        // Status grouping omits redundant inline status suffix; has_more with total == shown.
        let status_groups = vec![ReleaseNotesGroup {
            name: "Done".to_string(),
            issues: vec![ReleaseNotesIssue {
                key: "PROJ-9".to_string(),
                summary: "Ship it".to_string(),
                url: Some("https://example.atlassian.net/browse/PROJ-9".to_string()),
                issue_type: Some("Task".to_string()),
                status: Some("Done".to_string()),
                priority: None,
                assignee: None,
            }],
        }];
        let truncated = render_release_notes_markdown(
            &version,
            ReleaseNotesGroupBy::Status,
            1,
            1,
            true,
            &status_groups,
            &[],
        );
        assert!(
            truncated.contains("- **Issues:** 1 (more match)"),
            "{truncated}"
        );
        assert!(
            truncated
                .contains("- [PROJ-9](https://example.atlassian.net/browse/PROJ-9) — Ship it\n"),
            "{truncated}"
        );
        assert!(!truncated.contains("*(Done)*"), "{truncated}");
        assert!(
            truncated.contains("Showing the first 1 issues; more match."),
            "{truncated}"
        );
        markdown_to_validated_adf(&truncated)
            .expect("truncated release notes JFM must validate as ADF");
    }

    #[test]
    fn markdown_safe_http_url_rejects_control_chars_and_non_http() {
        assert!(markdown_safe_http_url("https://example.com/a\nb").is_none());
        assert!(markdown_safe_http_url("file:///etc/passwd").is_none());
        assert_eq!(
            markdown_safe_http_url("http://example.com/a b(c)").as_deref(),
            Some("http://example.com/a%20b%28c%29")
        );
    }

    #[tokio::test]
    async fn get_version_related_work_success_empty_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/relatedwork"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "relatedWorkId": "rw-1",
                    "category": "Documentation",
                    "title": "Release Guide",
                    "url": "https://example.atlassian.net/wiki/spaces/DOCS/pages/42",
                    "issueId": null
                },
                {
                    "relatedWorkId": "rw-2",
                    "category": "Issue",
                    "title": "   ",
                    "url": "",
                    "issueId": 10055
                },
                {
                    "relatedWorkId": null,
                    "category": "Communication",
                    "title": "Release notes",
                    "url": null
                }
            ])))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        // Surrounding whitespace is trimmed before building the request URL.
        let list = client.get_version_related_work(" 10000 ").await.unwrap();
        assert_eq!(list.version_id, "10000");
        assert_eq!(list.total, 3);
        assert_eq!(list.items[0].related_work_id.as_deref(), Some("rw-1"));
        assert_eq!(list.items[0].category, "Documentation");
        assert_eq!(list.items[0].title.as_deref(), Some("Release Guide"));
        assert_eq!(list.items[1].title, None);
        assert_eq!(list.items[1].url, None);
        assert_eq!(list.items[1].issue_id, Some(10055));
        assert_eq!(list.items[2].related_work_id, None);
        assert_eq!(list.items[2].category, "Communication");
        assert_eq!(list.items[2].title.as_deref(), Some("Release notes"));
        assert_eq!(list.items[2].url, None);

        // 404 version
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/99999/relatedwork"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        assert!(client.get_version_related_work("99999").await.is_err());

        // Blank and path-traversal IDs rejected before any request.
        let before = server.received_requests().await.unwrap().len();
        assert!(client.get_version_related_work("   ").await.is_err());
        assert!(client.get_version_related_work("../bad").await.is_err());
        assert!(client
            .get_version_release_notes("   ", ReleaseNotesOptions::default())
            .await
            .is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }

    #[tokio::test]
    async fn server_dc_is_refused_before_sending_requests() {
        let server = MockServer::start().await;
        let client = server_client(&server.uri());

        let err = client
            .get_version_related_work("10000")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Jira Server/Data Center"), "{err}");

        let err = client
            .get_version_release_notes("10000", ReleaseNotesOptions::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Jira Server/Data Center"), "{err}");

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_version_release_notes_combines_version_issues_and_related_work() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "1.2.0",
                "description": "Spring release",
                "projectId": 10001,
                "released": true,
                "archived": false,
                "startDate": "2026-03-01",
                "releaseDate": "2026-03-31"
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(serde_json::json!({
                "jql": "fixVersion = 10000 ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Add release notes command",
                            "status": {"name": "Done"},
                            "issuetype": {"name": "Story"},
                            "priority": {"name": "Medium"}
                        }
                    },
                    {
                        "key": "PROJ-2",
                        "fields": {
                            "summary": "Fix crash on empty version",
                            "status": {"name": "Done"},
                            "issuetype": {"name": "Bug"},
                            "priority": {"name": "High"}
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000/relatedwork"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "relatedWorkId": "rw-1",
                    "category": "Documentation",
                    "title": "Migration guide",
                    "url": "https://example.atlassian.net/wiki/spaces/DOCS/pages/10"
                },
                {
                    "relatedWorkId": null,
                    "category": "Communication",
                    "title": "Release notes",
                    "url": null
                }
            ])))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        let notes = client
            .get_version_release_notes(" 10000 ", ReleaseNotesOptions::default())
            .await
            .unwrap();

        assert_eq!(notes.version.name, "1.2.0");
        assert_eq!(notes.issue_count, 2);
        assert_eq!(notes.total_issues, 2);
        assert!(!notes.has_more);
        assert_eq!(notes.groups.len(), 2);
        assert_eq!(notes.groups[0].name, "Bug");
        assert_eq!(notes.groups[1].name, "Story");
        assert_eq!(notes.related_work.len(), 2);
        assert_eq!(notes.related_work[1].related_work_id, None);
        assert!(notes.markdown.contains("# Release notes: 1.2.0"));
        assert!(notes.markdown.contains("## Bug"));
        assert!(notes.markdown.contains("## Story"));
        assert!(notes.markdown.contains("## Related work"));
        assert!(notes
            .markdown
            .contains("- **Communication:** Release notes"));
        markdown_to_validated_adf(&notes.markdown).expect("valid ADF");
    }

    #[tokio::test]
    async fn get_version_release_notes_skips_related_work_and_filters_resolved() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "1.3.0",
                "released": false,
                "archived": false
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(serde_json::json!({
                "jql": "fixVersion = 10000 AND resolution IS NOT EMPTY ORDER BY key ASC"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": []
            })))
            .mount(&server)
            .await;

        // No mock mounted for `/relatedwork`: calling it would fail with 404.
        let client = cloud_client(&server.uri());
        let notes = client
            .get_version_release_notes(
                "10000",
                ReleaseNotesOptions {
                    group_by: ReleaseNotesGroupBy::None,
                    resolved_only: true,
                    include_related_work: false,
                    limit: 25,
                },
            )
            .await
            .unwrap();

        assert_eq!(notes.issue_count, 0);
        assert!(notes.related_work.is_empty());
        assert!(notes.markdown.contains("No issues found for this version."));
    }

    #[tokio::test]
    async fn get_version_release_notes_missing_version_fails_before_search() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/version/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Version not found"))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        let err = client
            .get_version_release_notes("404", ReleaseNotesOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err:#}");
        // Only the version GET was sent; search and relatedwork were not called.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
