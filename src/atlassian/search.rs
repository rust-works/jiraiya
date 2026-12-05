//! Combined search across Jira and Confluence in one call (rust-works/jiraiya#449).
//!
//! Runs Jira JQL (`text ~`) and Confluence CQL (`siteSearch ~`) concurrently on
//! the same task (preserving task-locals and cancellation), normalises both
//! into [`CombinedSearchHit`] entries carrying source, type, ID, title, URL,
//! plain-text excerpt and last-updated timestamp, and merges them by relevance
//! (interleaved) or by date (newest first).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use anyhow::{bail, Result};
use jiff::fmt::temporal::{Pieces, PiecesOffset};
use jiff::tz::Offset;
use jiff::Timestamp;
use serde::Serialize;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ConfluenceSearchResult, ConfluenceSearchResults, SearchExcerpt,
};
use crate::atlassian::convert::adf_to_plain_text;
use crate::atlassian::jira_types::{JiraIssue, JiraSearchResult};
use crate::atlassian::query_literal::{cql_literal, jql_literal};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::warnings;

/// Maximum characters kept in a client-side Jira description excerpt.
const JIRA_EXCERPT_CHARS: usize = 240;

/// Characters of leading context kept before a matched term in a highlighted
/// Jira excerpt.
const JIRA_EXCERPT_LEAD_CHARS: usize = 60;

/// Which product a combined search queries or a hit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SearchSource {
    /// Jira issues (`POST /rest/api/3/search/jql`, or `/rest/api/2/search` on
    /// Server/Data Center).
    Jira,
    /// Confluence content (`GET /wiki/rest/api/search`).
    Confluence,
}

impl SearchSource {
    /// Lowercase wire and display name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jira => "jira",
            Self::Confluence => "confluence",
        }
    }
}

impl fmt::Display for SearchSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SearchSource {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "jira" => Ok(Self::Jira),
            "confluence" => Ok(Self::Confluence),
            other => bail!("Invalid source {other:?}; expected \"jira\" or \"confluence\""),
        }
    }
}

/// How merged results across Jira and Confluence are ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SearchSort {
    /// Keep each product's relevance ranking and interleave hits round-robin so
    /// neither product buries the other.
    #[default]
    Relevance,
    /// Sort newest first by last-updated timestamp across both products.
    Date,
}

impl FromStr for SearchSort {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "relevance" => Ok(Self::Relevance),
            "date" => Ok(Self::Date),
            other => bail!("Invalid sort {other:?}; expected \"relevance\" or \"date\""),
        }
    }
}

/// Parameters for [`search_all`].
#[derive(Debug, Clone, Copy)]
pub struct CombinedSearchOptions<'a> {
    /// Full-text search query (must not be blank).
    pub query: &'a str,
    /// Products to search. Empty means both Jira and Confluence.
    pub sources: &'a [SearchSource],
    /// Optional Jira project key filter.
    pub project: Option<&'a str>,
    /// Optional Confluence space key filter.
    pub space: Option<&'a str>,
    /// Maximum merged results to return (`0` = unlimited).
    pub limit: u32,
    /// Ordering of merged results.
    pub sort: SearchSort,
    /// Excerpt mode for both products.
    pub excerpt: SearchExcerpt,
}

impl CombinedSearchOptions<'_> {
    /// Checks that the query is non-empty and that product-specific filters
    /// match the selected sources, before loading credentials or sending any
    /// HTTP request.
    pub fn validate(&self) -> Result<()> {
        validate_options(self).map(|_| ())
    }
}

/// A single hit from a combined Jira + Confluence search.
#[derive(Debug, Clone, Serialize)]
pub struct CombinedSearchHit {
    /// Product the hit came from: `jira` or `confluence`.
    pub source: SearchSource,
    /// Content type: `issue` for Jira; `page`, `blogpost`, `comment`,
    /// `attachment`, `folder`, `space`, … for Confluence.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Issue key (e.g. `PROJ-123`) for Jira, or content ID / space key for
    /// Confluence.
    pub id: String,
    /// Issue summary or Confluence title.
    pub title: String,
    /// Absolute link to the hit in the web UI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Plain-text excerpt around the match or start of the content. Absent when
    /// none is available or excerpts are disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    /// Last-updated timestamp (ISO 8601), when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Project key (Jira) or space key (Confluence), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// Jira issue type (e.g. `Bug`, `Task`). Absent for Confluence hits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Jira issue status (e.g. `In Progress`). Absent for Confluence hits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Per-source outcome reported alongside merged results.
#[derive(Debug, Clone, Serialize)]
pub struct SourceSearchSummary {
    /// Number of hits from this source included in `results`.
    pub returned: u32,
    /// Total matching hits reported by this source, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u32>,
    /// Whether this source has more matching items than were included in
    /// `results`.
    pub has_more: bool,
    /// Error message when this source failed while the other source succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Per-source summary wrapper for [`CombinedSearchResults`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct CombinedSearchSources {
    /// Jira search summary, present when Jira was queried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira: Option<SourceSearchSummary>,
    /// Confluence search summary, present when Confluence was queried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confluence: Option<SourceSearchSummary>,
}

/// Merged results from a combined Jira and Confluence search.
#[derive(Debug, Clone, Serialize)]
pub struct CombinedSearchResults {
    /// Merged hits from the queried products.
    pub results: Vec<CombinedSearchHit>,
    /// Number of hits returned in `results`.
    pub returned: u32,
    /// Whether more results match than were returned.
    pub has_more: bool,
    /// Per-source counts and any partial failure details.
    pub sources: CombinedSearchSources,
}

/// Checked, normalised search options ready to send requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedOptions<'a> {
    query: &'a str,
    run_jira: bool,
    run_confluence: bool,
    project: Option<&'a str>,
    space: Option<&'a str>,
    limit: u32,
    sort: SearchSort,
    excerpt: SearchExcerpt,
}

/// Validates and normalises combined search options before any HTTP request.
fn validate_options<'a>(options: &'a CombinedSearchOptions<'a>) -> Result<ValidatedOptions<'a>> {
    let query = options.query.trim();
    if query.is_empty() {
        bail!("Search query must not be empty");
    }
    let present = |value: Option<&'a str>| value.map(str::trim).filter(|v| !v.is_empty());
    let project = present(options.project);
    let space = present(options.space);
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
    Ok(ValidatedOptions {
        query,
        run_jira,
        run_confluence,
        project,
        space,
        limit: options.limit,
        sort: options.sort,
        excerpt: options.excerpt,
    })
}

/// Builds the Jira JQL query for a combined search.
pub(crate) fn build_combined_jql(query: &str, project: Option<&str>, sort: SearchSort) -> String {
    let mut clauses = Vec::new();
    if let Some(project) = project {
        clauses.push(format!("project = {}", jql_literal(project)));
    }
    clauses.push(format!("text ~ {}", jql_literal(query)));
    let mut jql = clauses.join(" AND ");
    if sort == SearchSort::Date {
        jql.push_str(" ORDER BY updated DESC");
    }
    jql
}

/// Builds the Confluence CQL query for a combined search.
pub(crate) fn build_combined_cql(query: &str, space: Option<&str>, sort: SearchSort) -> String {
    let mut clauses = Vec::new();
    if let Some(space) = space {
        clauses.push(format!("space = {}", cql_literal(space)));
    }
    clauses.push(format!("siteSearch ~ {}", cql_literal(query)));
    let mut cql = clauses.join(" AND ");
    if sort == SearchSort::Date {
        cql.push_str(" ORDER BY lastmodified DESC");
    }
    cql
}

/// Parses an ISO 8601 timestamp with a `Z` or numeric offset (including Jira's
/// `±hhmm` form without a colon) into a [`Timestamp`].
pub(crate) fn parse_timestamp(value: &str) -> Option<Timestamp> {
    let pieces = Pieces::parse(value.trim()).ok()?;
    let time = pieces.time()?;
    let datetime = pieces.date().to_datetime(time);
    let offset = match pieces.offset()? {
        PiecesOffset::Zulu => Offset::UTC,
        PiecesOffset::Numeric(numeric) => numeric.offset(),
        _ => return None, // patchcov: coverage ignore-line reason="jiff's PiecesOffset is non_exhaustive; it has no other variant to parse"
    };
    offset.to_timestamp(datetime).ok()
}

/// Searches Jira and/or Confluence according to `options` and returns merged
/// hits.
///
/// When both sources are queried, both searches run concurrently on the current
/// task via `tokio::join!` so task-locals (call target, request log context,
/// warnings, cancellation) apply to both. If one source succeeds and the other
/// fails, the successful source's hits are returned alongside a warning and
/// `sources.<failed>.error`. If all requested sources fail, returns an error.
pub async fn search_all(
    client: &AtlassianClient,
    options: &CombinedSearchOptions<'_>,
) -> Result<CombinedSearchResults> {
    let opts = validate_options(options)?;
    let jira_fields: Vec<String> = match opts.excerpt {
        SearchExcerpt::None => vec!["updated".to_string(), "project".to_string()],
        SearchExcerpt::Highlight | SearchExcerpt::Indexed => vec![
            "description".to_string(),
            "updated".to_string(),
            "project".to_string(),
        ],
    };

    let (jira_outcome, confluence_outcome) = match (opts.run_jira, opts.run_confluence) {
        (true, true) => {
            let jql = build_combined_jql(opts.query, opts.project, opts.sort);
            let cql = build_combined_cql(opts.query, opts.space, opts.sort);
            let (j, c) = tokio::join!(
                client.search_issues(&jql, opts.limit, &jira_fields),
                client.search_confluence(&cql, opts.limit, opts.excerpt),
            );
            (Some(j), Some(c))
        }
        (true, false) => {
            let jql = build_combined_jql(opts.query, opts.project, opts.sort);
            (
                Some(client.search_issues(&jql, opts.limit, &jira_fields).await),
                None,
            )
        }
        (false, true) => {
            let cql = build_combined_cql(opts.query, opts.space, opts.sort);
            (
                None,
                Some(
                    client
                        .search_confluence(&cql, opts.limit, opts.excerpt)
                        .await,
                ),
            )
        }
        (false, false) => unreachable!("validate_options always enables at least one source"), // patchcov: coverage ignore-line reason="validate_options always enables at least one source"
    };

    assemble_results(
        client.instance_url(),
        opts,
        jira_outcome,
        confluence_outcome,
    )
}

/// Combines the raw Jira and Confluence outcomes into a single
/// [`CombinedSearchResults`], handling partial and total failures.
fn assemble_results(
    instance_url: &str,
    opts: ValidatedOptions<'_>,
    jira_outcome: Option<Result<JiraSearchResult>>,
    confluence_outcome: Option<Result<ConfluenceSearchResults>>,
) -> Result<CombinedSearchResults> {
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
                "Both Jira and Confluence searches failed:\n  Jira: {j:#}\n  Confluence: {c:#}"
            ),
            (Some(j), None) => Err(j),
            (None, Some(c)) => Err(c),
            (None, None) => unreachable!("at least one source was queried"), // patchcov: coverage ignore-line reason="validate_options always enables at least one source"
        };
    }

    if let Some(err) = &jira_err {
        warnings::report(format!(
            "Jira search failed ({err:#}); showing Confluence results only"
        ));
    }
    if let Some(err) = &conf_err {
        warnings::report(format!(
            "Confluence search failed ({err:#}); showing Jira results only"
        ));
    }

    let jira_hits: Vec<CombinedSearchHit> = jira_ok
        .as_ref()
        .map(|res| {
            res.issues
                .iter()
                .map(|issue| jira_hit(instance_url, issue, opts.query, opts.excerpt))
                .collect()
        })
        .unwrap_or_default();
    let conf_hits: Vec<CombinedSearchHit> = conf_ok
        .as_ref()
        .map(|res| res.results.iter().map(confluence_hit).collect())
        .unwrap_or_default();

    let jira_fetched = jira_hits.len() as u32;
    let conf_fetched = conf_hits.len() as u32;

    let mut merged = merge_hits(jira_hits, conf_hits, opts.sort);
    if opts.limit > 0 {
        merged.truncate(opts.limit as usize);
    }

    let jira_returned = merged
        .iter()
        .filter(|h| h.source == SearchSource::Jira)
        .count() as u32;
    let conf_returned = merged
        .iter()
        .filter(|h| h.source == SearchSource::Confluence)
        .count() as u32;

    let jira_summary = match (jira_ok, jira_err) {
        (Some(res), _) => Some(SourceSearchSummary {
            returned: jira_returned,
            total: Some(res.total.max(jira_fetched)),
            has_more: res.has_more || jira_fetched > jira_returned,
            error: None,
        }),
        (None, Some(err)) => Some(SourceSearchSummary {
            returned: 0,
            total: None,
            has_more: false,
            error: Some(format!("{err:#}")),
        }),
        (None, None) => None,
    };

    let conf_summary = match (conf_ok, conf_err) {
        (Some(res), _) => Some(SourceSearchSummary {
            returned: conf_returned,
            total: res
                .total_size
                .map(|t| t.max(conf_fetched))
                .or_else(|| (!res.has_more).then_some(conf_fetched)),
            has_more: res.has_more || conf_fetched > conf_returned,
            error: None,
        }),
        (None, Some(err)) => Some(SourceSearchSummary {
            returned: 0,
            total: None,
            has_more: false,
            error: Some(format!("{err:#}")),
        }),
        (None, None) => None,
    };

    let has_more = jira_summary.as_ref().is_some_and(|s| s.has_more)
        || conf_summary.as_ref().is_some_and(|s| s.has_more);
    let returned = merged.len() as u32;

    Ok(CombinedSearchResults {
        results: merged,
        returned,
        has_more,
        sources: CombinedSearchSources {
            jira: jira_summary,
            confluence: conf_summary,
        },
    })
}

/// Merges Jira and Confluence hits according to `sort`.
fn merge_hits(
    jira: Vec<CombinedSearchHit>,
    confluence: Vec<CombinedSearchHit>,
    sort: SearchSort,
) -> Vec<CombinedSearchHit> {
    match sort {
        SearchSort::Relevance => {
            let mut merged = Vec::with_capacity(jira.len() + confluence.len());
            let mut j = jira.into_iter();
            let mut c = confluence.into_iter();
            loop {
                match (j.next(), c.next()) {
                    (Some(a), Some(b)) => {
                        merged.push(a);
                        merged.push(b);
                    }
                    (Some(a), None) => {
                        merged.push(a);
                        merged.extend(j);
                        break;
                    }
                    (None, Some(b)) => {
                        merged.push(b);
                        merged.extend(c);
                        break;
                    }
                    (None, None) => break,
                }
            }
            merged
        }
        SearchSort::Date => {
            let mut merged: Vec<(Option<Timestamp>, CombinedSearchHit)> = jira
                .into_iter()
                .chain(confluence)
                .map(|hit| {
                    let ts = hit.updated.as_deref().and_then(parse_timestamp);
                    (ts, hit)
                })
                .collect();
            // Stable sort: dated hits newest first, undated hits last in their
            // original order.
            merged.sort_by(|(a, _), (b, _)| match (a, b) {
                (Some(a), Some(b)) => b.cmp(a),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            });
            merged.into_iter().map(|(_, hit)| hit).collect()
        }
    }
}

/// Converts a Jira search issue into a [`CombinedSearchHit`].
fn jira_hit(
    instance_url: &str,
    issue: &JiraIssue,
    query: &str,
    excerpt: SearchExcerpt,
) -> CombinedSearchHit {
    let url = path_segment("issue key", issue.key.trim())
        .ok()
        .map(|seg| format!("{}/browse/{seg}", instance_url.trim_end_matches('/')));
    let updated = issue
        .custom_fields
        .iter()
        .find(|f| f.id == "updated")
        .and_then(|f| f.value.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let container = issue
        .custom_fields
        .iter()
        .find(|f| f.id == "project")
        .and_then(|f| f.value.get("key").and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            issue
                .key
                .split_once('-')
                .map(|(proj, _)| proj.to_string())
                .filter(|proj| !proj.is_empty())
        });
    let excerpt = jira_excerpt(issue, query, excerpt);

    CombinedSearchHit {
        source: SearchSource::Jira,
        content_type: "issue".to_string(),
        id: issue.key.clone(),
        title: issue.summary.clone(),
        url,
        excerpt,
        updated,
        container,
        issue_type: issue.issue_type.clone(),
        status: issue.status.clone(),
    }
}

/// Converts a Confluence search hit into a [`CombinedSearchHit`].
fn confluence_hit(hit: &ConfluenceSearchResult) -> CombinedSearchHit {
    CombinedSearchHit {
        source: SearchSource::Confluence,
        content_type: hit.content_type.clone(),
        id: hit.id.clone(),
        title: hit.title.clone(),
        url: hit.url.clone(),
        excerpt: hit.excerpt.clone(),
        updated: hit.last_modified.clone(),
        container: (!hit.space_key.is_empty()).then(|| hit.space_key.clone()),
        issue_type: None,
        status: None,
    }
}

/// Extracts a plain-text excerpt from a Jira issue's description.
fn jira_excerpt(issue: &JiraIssue, query: &str, mode: SearchExcerpt) -> Option<String> {
    if mode == SearchExcerpt::None {
        return None;
    }
    let raw = issue
        .description_adf
        .as_ref()
        .and_then(|v| serde_json::from_value::<AdfDocument>(v.clone()).ok())
        .map(|doc| adf_to_plain_text(&doc))
        .or_else(|| {
            issue
                .custom_fields
                .iter()
                .find(|f| f.id == "description")
                .and_then(|f| f.value.as_str())
                .map(str::to_string)
        })?;
    let normalised = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalised.is_empty() {
        return None;
    }
    Some(build_excerpt(&normalised, query, mode))
}

/// Clips `text` (already whitespace-normalised) to [`JIRA_EXCERPT_CHARS`],
/// centring around the first case-insensitive match of `query` (or its first
/// term) when `mode` is [`SearchExcerpt::Highlight`].
fn build_excerpt(text: &str, query: &str, mode: SearchExcerpt) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= JIRA_EXCERPT_CHARS {
        return text.to_string();
    }

    let start = if mode == SearchExcerpt::Highlight {
        let matched = find_query_match(&chars, query);
        match matched {
            Some(pos) if pos > JIRA_EXCERPT_LEAD_CHARS => {
                let raw_start = pos - JIRA_EXCERPT_LEAD_CHARS;
                // Snap forward to the start of the next word when within a
                // short window so excerpts do not begin mid-word.
                chars[raw_start..pos]
                    .iter()
                    .position(|c| *c == ' ')
                    .map_or(raw_start, |space| raw_start + space + 1)
            }
            _ => 0,
        }
    } else {
        0
    };

    let end = (start + JIRA_EXCERPT_CHARS).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    let trimmed = slice.trim();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{prefix}{trimmed}{suffix}")
}

/// Finds the starting char index in `chars` of the full `query` (case-
/// insensitive), falling back to the first non-empty term of `query`.
fn find_query_match(chars: &[char], query: &str) -> Option<usize> {
    let trimmed = query.trim();
    if let Some(pos) = find_match_char_offset(chars, trimmed) {
        return Some(pos);
    }
    trimmed
        .split_whitespace()
        .map(|token| token.trim_matches(|c: char| matches!(c, '"' | '\'' | '*')))
        .filter(|token| !token.is_empty())
        .find_map(|token| find_match_char_offset(chars, token))
}

/// Case-insensitive substring search returning the starting character index in
/// `chars`. Safe for characters whose lowercase expansion changes length.
fn find_match_char_offset(chars: &[char], needle: &str) -> Option<usize> {
    let needle_lower: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return None;
    }
    let mut lower = Vec::with_capacity(chars.len());
    let mut orig_idx = Vec::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        for lc in c.to_lowercase() {
            lower.push(lc);
            orig_idx.push(i);
        }
    }
    lower
        .windows(needle_lower.len())
        .position(|window| window == needle_lower.as_slice())
        .map(|pos| orig_idx[pos])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraCustomField;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn default_opts(query: &str) -> CombinedSearchOptions<'_> {
        CombinedSearchOptions {
            query,
            sources: &[],
            project: None,
            space: None,
            limit: 25,
            sort: SearchSort::Relevance,
            excerpt: SearchExcerpt::Highlight,
        }
    }

    // ── Enum parsing & display ─────────────────────────────────────

    #[test]
    fn search_source_parses_and_formats() {
        assert_eq!("jira".parse::<SearchSource>().unwrap(), SearchSource::Jira);
        assert_eq!(
            " CONFLUENCE ".parse::<SearchSource>().unwrap(),
            SearchSource::Confluence
        );
        assert_eq!(SearchSource::Jira.to_string(), "jira");
        assert_eq!(SearchSource::Confluence.to_string(), "confluence");
        let err = "bitbucket".parse::<SearchSource>().unwrap_err().to_string();
        assert!(err.contains("Invalid source"), "{err}");
    }

    #[test]
    fn search_sort_parses() {
        assert_eq!(
            "relevance".parse::<SearchSort>().unwrap(),
            SearchSort::Relevance
        );
        assert_eq!(" DATE ".parse::<SearchSort>().unwrap(), SearchSort::Date);
        let err = "title".parse::<SearchSort>().unwrap_err().to_string();
        assert!(err.contains("Invalid sort"), "{err}");
    }

    // ── Option validation & query builders ─────────────────────────

    #[test]
    fn validate_options_rejects_blank_query_and_mismatched_filters() {
        assert!(validate_options(&default_opts("   ")).is_err());

        let only_conf = [SearchSource::Confluence];
        let err = validate_options(&CombinedSearchOptions {
            sources: &only_conf,
            project: Some("PROJ"),
            ..default_opts("auth")
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("project filter"), "{err}");

        let only_jira = [SearchSource::Jira];
        let err = validate_options(&CombinedSearchOptions {
            sources: &only_jira,
            space: Some("ENG"),
            ..default_opts("auth")
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("space filter"), "{err}");

        // Blank filters are ignored even when the other source is excluded.
        let opts = CombinedSearchOptions {
            sources: &only_jira,
            space: Some("  "),
            project: Some(" PROJ "),
            ..default_opts(" auth ")
        };
        let ok = validate_options(&opts).unwrap();
        assert_eq!(ok.query, "auth");
        assert_eq!(ok.project, Some("PROJ"));
        assert_eq!(ok.space, None);
    }

    #[test]
    fn query_builders_escape_literals_and_apply_sort() {
        assert_eq!(
            build_combined_jql(r#"a"b"#, None, SearchSort::Relevance),
            r#"text ~ "a\"b""#
        );
        assert_eq!(
            build_combined_jql("deploy", Some("PROJ"), SearchSort::Date),
            r#"project = "PROJ" AND text ~ "deploy" ORDER BY updated DESC"#
        );
        assert_eq!(
            build_combined_cql("x\\", None, SearchSort::Relevance),
            r#"siteSearch ~ "x\\ ""#
        );
        assert_eq!(
            build_combined_cql("deploy", Some("ENG"), SearchSort::Date),
            r#"space = "ENG" AND siteSearch ~ "deploy" ORDER BY lastmodified DESC"#
        );
    }

    // ── Timestamp parsing & merging ────────────────────────────────

    #[test]
    fn parse_timestamp_handles_zulu_and_jira_offsets() {
        let z = parse_timestamp("2026-11-30T03:07:42.000Z").unwrap();
        let jira_utc = parse_timestamp("2026-11-30T03:07:42.000+0000").unwrap();
        let jira_plus10 = parse_timestamp("2026-11-30T13:07:42.000+1000").unwrap();
        assert_eq!(z, jira_utc);
        assert_eq!(z, jira_plus10);
        assert_eq!(parse_timestamp("not-a-date"), None);
        assert_eq!(parse_timestamp("2026-11-30"), None);
        assert_eq!(parse_timestamp("2026-11-30T03:07:42"), None);
    }

    fn hit(source: SearchSource, id: &str, updated: Option<&str>) -> CombinedSearchHit {
        CombinedSearchHit {
            source,
            content_type: if source == SearchSource::Jira {
                "issue".to_string()
            } else {
                "page".to_string()
            },
            id: id.to_string(),
            title: id.to_string(),
            url: None,
            excerpt: None,
            updated: updated.map(String::from),
            container: None,
            issue_type: None,
            status: None,
        }
    }

    #[test]
    fn merge_hits_relevance_interleaves_and_drains_longer_side() {
        let jira = vec![
            hit(SearchSource::Jira, "J-1", None),
            hit(SearchSource::Jira, "J-2", None),
            hit(SearchSource::Jira, "J-3", None),
        ];
        let conf = vec![hit(SearchSource::Confluence, "C-1", None)];
        let ids: Vec<_> = merge_hits(jira, conf, SearchSort::Relevance)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, ["J-1", "C-1", "J-2", "J-3"]);

        // Confluence longer than Jira.
        let jira = vec![hit(SearchSource::Jira, "J-1", None)];
        let conf = vec![
            hit(SearchSource::Confluence, "C-1", None),
            hit(SearchSource::Confluence, "C-2", None),
        ];
        let ids: Vec<_> = merge_hits(jira, conf, SearchSort::Relevance)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, ["J-1", "C-1", "C-2"]);
    }

    #[test]
    fn merge_hits_date_sorts_newest_first_and_places_undated_last() {
        let jira = vec![
            hit(
                SearchSource::Jira,
                "J-old",
                Some("2026-11-01T10:00:00.000+0000"),
            ),
            hit(SearchSource::Jira, "J-none", None),
            hit(
                SearchSource::Jira,
                "J-new",
                Some("2026-11-30T15:00:00.000+0200"),
            ),
        ];
        let conf = vec![
            hit(
                SearchSource::Confluence,
                "C-mid",
                Some("2026-11-15T12:00:00.000Z"),
            ),
            hit(SearchSource::Confluence, "C-none", None),
            hit(
                SearchSource::Confluence,
                "C-newest",
                Some("2026-11-30T14:00:00.000Z"),
            ),
        ];
        // J-new is 13:00Z, C-newest is 14:00Z.
        let ids: Vec<_> = merge_hits(jira, conf, SearchSort::Date)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(
            ids,
            ["C-newest", "J-new", "C-mid", "J-old", "J-none", "C-none"]
        );
    }

    // ── Excerpt building ───────────────────────────────────────────

    fn issue_with_description(
        desc: Option<serde_json::Value>,
        raw_desc: Option<&str>,
    ) -> JiraIssue {
        let mut custom_fields = Vec::new();
        if let Some(raw) = raw_desc {
            custom_fields.push(JiraCustomField {
                id: "description".to_string(),
                name: "Description".to_string(),
                value: serde_json::Value::String(raw.to_string()),
            });
        }
        JiraIssue {
            key: "PROJ-1".to_string(),
            summary: "Summary".to_string(),
            description_adf: desc,
            status: Some("Open".to_string()),
            issue_type: Some("Bug".to_string()),
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            parent: None,
            custom_fields,
        }
    }

    #[test]
    fn jira_excerpt_modes_and_unicode_safety() {
        let long_body = format!(
            "{} needle in haystack {}",
            "prefix word ".repeat(25),
            "trailing word ".repeat(25)
        );
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": long_body}]}]
        });
        let issue = issue_with_description(Some(adf), None);

        // None mode omits excerpt.
        assert_eq!(jira_excerpt(&issue, "needle", SearchExcerpt::None), None);

        // Highlight mode centres around the match and adds leading & trailing ellipsis.
        let highlighted = jira_excerpt(&issue, "NEEDLE", SearchExcerpt::Highlight).unwrap();
        assert!(highlighted.starts_with('…'), "{highlighted}");
        assert!(highlighted.ends_with('…'), "{highlighted}");
        assert!(highlighted.contains("needle in haystack"), "{highlighted}");

        // Multi-word query falls back to first term when full phrase is absent.
        let token_match =
            jira_excerpt(&issue, "\"haystack\" unmatched", SearchExcerpt::Highlight).unwrap();
        assert!(token_match.contains("haystack"), "{token_match}");

        // Indexed mode starts at the beginning.
        let indexed = jira_excerpt(&issue, "needle", SearchExcerpt::Indexed).unwrap();
        assert!(indexed.starts_with("prefix word"), "{indexed}");
        assert!(indexed.ends_with('…'), "{indexed}");

        // Non-ADF string description (e.g. Server/DC wiki text) works too.
        let raw_issue = issue_with_description(None, Some("Short\n  wiki   body"));
        assert_eq!(
            jira_excerpt(&raw_issue, "wiki", SearchExcerpt::Highlight).as_deref(),
            Some("Short wiki body")
        );

        // Empty description yields None.
        let blank_issue = issue_with_description(None, Some("   "));
        assert_eq!(
            jira_excerpt(&blank_issue, "x", SearchExcerpt::Highlight),
            None
        );

        // Unicode case expansion (Turkish İ -> i + combining dot) never panics.
        let unicode = format!("{} İSTANBUL {}", "αβγ ".repeat(60), "δεζ ".repeat(60));
        let clipped = build_excerpt(&unicode, "istanbul", SearchExcerpt::Highlight);
        assert!(
            clipped.contains("İSTANBUL") || clipped.starts_with("αβγ"),
            "{clipped}"
        );
        assert_eq!(find_match_char_offset(&['a', 'b'], ""), None);
    }

    // ── Wiremock end-to-end search_all tests ───────────────────────

    async fn mount_jql_valid(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(server)
            .await;
    }

    async fn mount_jira_search(
        server: &MockServer,
        issues: serde_json::Value,
        next_token: Option<&str>,
    ) {
        let mut body = serde_json::json!({ "issues": issues });
        if let Some(token) = next_token {
            body["nextPageToken"] = serde_json::json!(token);
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn mount_confluence_search(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn search_all_merges_jira_and_confluence_in_relevance_and_date_order() {
        let server = MockServer::start().await;
        mount_jql_valid(&server).await;
        mount_jira_search(
            &server,
            serde_json::json!([
                {
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Login timeout",
                        "status": {"name": "In Progress"},
                        "issuetype": {"name": "Bug"},
                        "project": {"key": "PROJ"},
                        "updated": "2026-11-28T10:00:00.000+0000",
                        "description": {
                            "version": 1,
                            "type": "doc",
                            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Timeout during login"}]}]
                        }
                    }
                },
                {
                    "key": "PROJ-2",
                    "fields": {
                        "summary": "Older login fix",
                        "status": {"name": "Done"},
                        "issuetype": {"name": "Task"},
                        "updated": "2026-11-20T08:00:00.000+0000"
                    }
                }
            ]),
            None,
        )
        .await;
        mount_confluence_search(
            &server,
            serde_json::json!({
                "results": [
                    {
                        "content": {"id": "100", "type": "page", "title": "Login Architecture", "space": {"key": "ENG"}},
                        "url": "/spaces/ENG/pages/100/Login+Architecture",
                        "excerpt": "The @@@hl@@@login@@@endhl@@@ flow uses OAuth.",
                        "lastModified": "2026-11-30T12:00:00.000Z"
                    }
                ],
                "totalSize": 1,
                "_links": {"base": format!("{}/wiki", server.uri())}
            }),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        // Relevance order interleaves Jira and Confluence.
        let rel = search_all(&client, &default_opts("login")).await.unwrap();
        let ids: Vec<_> = rel.results.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["PROJ-1", "100", "PROJ-2"]);
        assert_eq!(rel.returned, 3);
        assert!(!rel.has_more);
        assert_eq!(rel.results[0].source, SearchSource::Jira);
        assert_eq!(rel.results[0].content_type, "issue");
        assert_eq!(
            rel.results[0].url.as_deref(),
            Some(format!("{}/browse/PROJ-1", server.uri()).as_str())
        );
        assert_eq!(
            rel.results[0].excerpt.as_deref(),
            Some("Timeout during login")
        );
        assert_eq!(rel.results[0].container.as_deref(), Some("PROJ"));
        assert_eq!(rel.results[0].issue_type.as_deref(), Some("Bug"));
        assert_eq!(rel.results[0].status.as_deref(), Some("In Progress"));
        // PROJ-2 had no `project` field, falls back to key prefix.
        assert_eq!(rel.results[2].container.as_deref(), Some("PROJ"));
        assert_eq!(rel.results[1].source, SearchSource::Confluence);
        assert_eq!(rel.results[1].content_type, "page");
        assert_eq!(rel.results[1].container.as_deref(), Some("ENG"));
        assert_eq!(
            rel.results[1].excerpt.as_deref(),
            Some("The login flow uses OAuth.")
        );
        assert_eq!(rel.sources.jira.as_ref().unwrap().returned, 2);
        assert_eq!(rel.sources.jira.as_ref().unwrap().total, Some(2));
        assert_eq!(rel.sources.confluence.as_ref().unwrap().returned, 1);
        assert_eq!(rel.sources.confluence.as_ref().unwrap().total, Some(1));

        // Date order puts Confluence (Nov 30) before PROJ-1 (Nov 28) before PROJ-2 (Nov 20).
        let by_date = search_all(
            &client,
            &CombinedSearchOptions {
                sort: SearchSort::Date,
                ..default_opts("login")
            },
        )
        .await
        .unwrap();
        let ids: Vec<_> = by_date.results.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["100", "PROJ-1", "PROJ-2"]);

        // Limit truncates merged results and sets has_more accurately.
        let limited = search_all(
            &client,
            &CombinedSearchOptions {
                limit: 2,
                ..default_opts("login")
            },
        )
        .await
        .unwrap();
        assert_eq!(limited.returned, 2);
        assert!(limited.has_more);
        assert!(limited.sources.jira.as_ref().unwrap().has_more);
        assert!(!limited.sources.confluence.as_ref().unwrap().has_more);
    }

    #[tokio::test]
    async fn search_all_single_source_only_queries_selected_product() {
        let server = MockServer::start().await;
        mount_jql_valid(&server).await;
        mount_jira_search(
            &server,
            serde_json::json!([{"key": "P-1", "fields": {"summary": "One"}}]),
            None,
        )
        .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let res = search_all(
            &client,
            &CombinedSearchOptions {
                sources: &[SearchSource::Jira],
                project: Some("P"),
                excerpt: SearchExcerpt::None,
                ..default_opts("one")
            },
        )
        .await
        .unwrap();
        assert_eq!(res.returned, 1);
        assert!(res.sources.jira.is_some());
        assert!(res.sources.confluence.is_none());
        assert_eq!(res.results[0].excerpt, None);

        // Verify Confluence endpoint was never called.
        let reqs = server.received_requests().await.unwrap();
        assert!(reqs.iter().all(|r| !r.url.path().contains("/wiki/")));
        // And `description` was not requested when excerpt == None.
        let search_req = reqs
            .iter()
            .find(|r| r.url.path() == "/rest/api/3/search/jql")
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&search_req.body).unwrap();
        let fields = body["fields"].as_array().unwrap();
        assert!(!fields.iter().any(|f| f == "description"), "{fields:?}");
    }

    #[tokio::test]
    async fn search_all_confluence_only_queries_confluence_with_space() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .and(query_param("cql", r#"space = "ENG" AND siteSearch ~ "arch""#))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "55", "type": "blogpost", "title": "Arch", "space": {"key": "ENG"}}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let res = search_all(
            &client,
            &CombinedSearchOptions {
                sources: &[SearchSource::Confluence],
                space: Some("ENG"),
                ..default_opts("arch")
            },
        )
        .await
        .unwrap();
        assert_eq!(res.returned, 1);
        assert!(res.sources.jira.is_none());
        let conf = res.sources.confluence.unwrap();
        assert_eq!(conf.returned, 1);
        assert_eq!(conf.total, Some(1));
        assert!(!conf.has_more);
    }

    #[tokio::test]
    async fn search_all_partial_failure_returns_other_source_with_warning() {
        // Confluence fails (404), Jira succeeds.
        let server = MockServer::start().await;
        mount_jql_valid(&server).await;
        mount_jira_search(
            &server,
            serde_json::json!([{"key": "P-1", "fields": {"summary": "Only Jira"}}]),
            None,
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (res, warned) = warnings::collect(search_all(&client, &default_opts("only"))).await;
        let res = res.unwrap();
        assert_eq!(res.returned, 1);
        assert_eq!(res.results[0].id, "P-1");
        assert!(res.sources.confluence.as_ref().unwrap().error.is_some());
        assert_eq!(warned.len(), 1);
        assert!(warned[0].contains("Confluence search failed"), "{warned:?}");

        // Jira fails (500), Confluence succeeds.
        let server = MockServer::start().await;
        mount_jql_valid(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(500).set_body_string("Boom"))
            .mount(&server)
            .await;
        mount_confluence_search(
            &server,
            serde_json::json!({
                "results": [{"content": {"id": "77", "type": "page", "title": "Only Conf", "space": {"key": "S"}}}]
            }),
        )
        .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (res, warned) = warnings::collect(search_all(&client, &default_opts("only"))).await;
        let res = res.unwrap();
        assert_eq!(res.returned, 1);
        assert_eq!(res.results[0].id, "77");
        assert!(res.sources.jira.as_ref().unwrap().error.is_some());
        assert_eq!(warned.len(), 1);
        assert!(warned[0].contains("Jira search failed"), "{warned:?}");
    }

    #[tokio::test]
    async fn search_all_fails_when_all_requested_sources_fail() {
        let server = MockServer::start().await;
        mount_jql_valid(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(500).set_body_string("Jira down"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(503).set_body_string("Conf down"))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let err = search_all(&client, &default_opts("test"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Both Jira and Confluence searches failed"),
            "{err}"
        );

        let err = search_all(
            &client,
            &CombinedSearchOptions {
                sources: &[SearchSource::Jira],
                ..default_opts("test")
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("500"), "{err}");

        let err = search_all(
            &client,
            &CombinedSearchOptions {
                sources: &[SearchSource::Confluence],
                ..default_opts("test")
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("503"), "{err}");
    }
}
