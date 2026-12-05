//! MCP tool handler for searching Jira and Confluence in one call
//! (rust-works/jiraiya#449).

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::SearchExcerpt;
use crate::atlassian::search::{search_all, CombinedSearchOptions, SearchSort, SearchSource};
use crate::cli::atlassian::helpers::create_client;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;

/// Default result cap for the MCP `atlassian_search` tool (matches
/// `jira_search` and `confluence_search`).
const DEFAULT_LIMIT: u32 = 20;

/// Parameters for the `atlassian_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AtlassianSearchParams {
    /// Full-text search query (e.g. `"deploy pipeline"`), matched against Jira
    /// `text ~` and Confluence `siteSearch ~`. Must not be empty.
    pub query: String,
    /// Products to search, e.g. `["jira"]`, `["confluence"]` or `["jira",
    /// "confluence"]`. Comma-separated entries are also accepted. Defaults to
    /// searching both Jira and Confluence.
    #[serde(default)]
    pub sources: Option<Vec<String>>,
    /// Optional Jira project key to scope Jira results (e.g. `PROJ`). Cannot
    /// be used when Jira is excluded from `sources`.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional Confluence space key to scope Confluence results (e.g. `ENG`).
    /// Cannot be used when Confluence is excluded from `sources`.
    #[serde(default)]
    pub space: Option<String>,
    /// Maximum number of merged results (`0` = unlimited). Defaults to `20`.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Ordering of merged results: `relevance` (default; keeps each product's
    /// relevance order and interleaves hits) or `date` (newest first by
    /// last-updated timestamp across both products).
    #[serde(default)]
    pub sort: Option<String>,
    /// Excerpt returned with each hit: `highlight` (default; text around the
    /// match), `indexed` (start of the indexed text or description) or `none`
    /// (omits excerpts).
    #[serde(default)]
    pub excerpt: Option<String>,
}

/// Parsed, validated parameter values ready to drive [`search_all`].
#[derive(Debug)]
struct ParsedSearchParams<'a> {
    query: &'a str,
    sources: Vec<SearchSource>,
    project: Option<&'a str>,
    space: Option<&'a str>,
    limit: u32,
    sort: SearchSort,
    excerpt: SearchExcerpt,
}

impl<'a> ParsedSearchParams<'a> {
    fn parse(params: &'a AtlassianSearchParams) -> Result<Self> {
        let mut sources = Vec::new();
        if let Some(raw_sources) = &params.sources {
            for entry in raw_sources {
                for item in entry.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let parsed: SearchSource = item.parse()?;
                    if !sources.contains(&parsed) {
                        sources.push(parsed);
                    }
                }
            }
        }
        let sort = match params
            .sort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => raw.parse::<SearchSort>()?,
            None => SearchSort::Relevance,
        };
        let excerpt = match params
            .excerpt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => raw.parse::<SearchExcerpt>()?,
            None => SearchExcerpt::Highlight,
        };
        let parsed = Self {
            query: &params.query,
            sources,
            project: params.project.as_deref(),
            space: params.space.as_deref(),
            limit: params.limit.unwrap_or(DEFAULT_LIMIT),
            sort,
            excerpt,
        };
        parsed.as_options().validate()?;
        Ok(parsed)
    }

    fn as_options(&self) -> CombinedSearchOptions<'_> {
        CombinedSearchOptions {
            query: self.query,
            sources: &self.sources,
            project: self.project,
            space: self.space,
            limit: self.limit,
            sort: self.sort,
            excerpt: self.excerpt,
        }
    }
}

#[allow(missing_docs)] // #[tool_router] generates a pub `atlassian_search_tool_router` fn.
#[tool_router(router = atlassian_search_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: search Jira issues and Confluence content in one call.
    #[tool(
        description = "Search Jira issues and Confluence content in one call and return merged \
                       results. Queries Jira (`text ~`) and Confluence (`siteSearch ~`) \
                       concurrently and returns each hit's `source` (`jira` or `confluence`), \
                       `type` (`issue`, `page`, `blogpost`, `comment`, `attachment`, `folder`, \
                       `space`, ...), `id` (issue key or content ID), `title`, absolute `url`, \
                       plain-text `excerpt`, `updated` timestamp, `container` (project or space \
                       key), and for Jira hits `issue_type` and `status`. Example: \
                       `{\"query\": \"login timeout\", \"sort\": \"date\", \"limit\": 10}`. \
                       If one product fails while both are queried, the other product's results \
                       are still returned with a warning and `sources.<product>.error`. Use \
                       `jira_search` or `confluence_search` instead when you need raw JQL/CQL or \
                       product-specific filters (status, assignee, Confluence content types, \
                       custom fields). Read-only. Output is YAML. Mirrors `jiraiya search`.",
        annotations(
            title = "Search Jira and Confluence",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn atlassian_search(
        &self,
        Parameters(params): Parameters<AtlassianSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let parsed = ParsedSearchParams::parse(&params)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let yaml = run_atlassian_search_parsed(&client, &parsed)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

/// Runs `atlassian_search` against an injected `client` (testable seam).
async fn run_atlassian_search_parsed(
    client: &AtlassianClient,
    parsed: &ParsedSearchParams<'_>,
) -> Result<String> {
    let results = search_all(client, &parsed.as_options()).await?;
    serde_norway::to_string(&results).context("Failed to serialize combined search results as YAML")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn params(query: &str) -> AtlassianSearchParams {
        AtlassianSearchParams {
            query: query.to_string(),
            sources: None,
            project: None,
            space: None,
            limit: None,
            sort: None,
            excerpt: None,
        }
    }

    #[test]
    fn parses_valid_parameters_and_rejects_invalid_ones() {
        let input = AtlassianSearchParams {
            sources: Some(vec!["jira, confluence".to_string(), "jira".to_string()]),
            project: Some("PROJ".to_string()),
            space: Some("ENG".to_string()),
            limit: Some(15),
            sort: Some("date".to_string()),
            excerpt: Some("indexed".to_string()),
            ..params("login")
        };
        let parsed = ParsedSearchParams::parse(&input).unwrap();
        assert_eq!(
            parsed.sources,
            [SearchSource::Jira, SearchSource::Confluence]
        );
        assert_eq!(parsed.limit, 15);
        assert_eq!(parsed.sort, SearchSort::Date);
        assert_eq!(parsed.excerpt, SearchExcerpt::Indexed);

        // Blank optional strings fall back to defaults.
        let blank_input = AtlassianSearchParams {
            sort: Some("  ".to_string()),
            excerpt: Some(String::new()),
            ..params("login")
        };
        let defaults = ParsedSearchParams::parse(&blank_input).unwrap();
        assert_eq!(defaults.limit, DEFAULT_LIMIT);
        assert_eq!(defaults.sort, SearchSort::Relevance);
        assert_eq!(defaults.excerpt, SearchExcerpt::Highlight);

        // Invalid enum values and mismatched filters are rejected.
        for bad in [
            params("   "),
            AtlassianSearchParams {
                sources: Some(vec!["trello".to_string()]),
                ..params("x")
            },
            AtlassianSearchParams {
                sort: Some("alpha".to_string()),
                ..params("x")
            },
            AtlassianSearchParams {
                excerpt: Some("full".to_string()),
                ..params("x")
            },
            AtlassianSearchParams {
                sources: Some(vec!["jira".to_string()]),
                space: Some("ENG".to_string()),
                ..params("x")
            },
        ] {
            assert!(ParsedSearchParams::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn run_atlassian_search_returns_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [{
                    "key": "PROJ-7",
                    "fields": {
                        "summary": "OAuth token rotation",
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Story"},
                        "updated": "2026-11-30T10:00:00.000+0000"
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "321", "type": "page", "title": "OAuth Guide", "space": {"key": "SEC"}},
                    "url": "/spaces/SEC/pages/321/OAuth+Guide",
                    "excerpt": "How OAuth tokens rotate",
                    "lastModified": "2026-11-29T08:00:00.000Z"
                }],
                "totalSize": 1,
                "_links": {"base": format!("{}/wiki", server.uri())}
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let p = params("oauth");
        let parsed = ParsedSearchParams::parse(&p).unwrap();
        let yaml = run_atlassian_search_parsed(&client, &parsed).await.unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["returned"].as_u64(), Some(2));
        assert_eq!(value["has_more"].as_bool(), Some(false));
        assert_eq!(value["results"][0]["source"].as_str(), Some("jira"));
        assert_eq!(value["results"][0]["id"].as_str(), Some("PROJ-7"));
        assert_eq!(value["results"][1]["source"].as_str(), Some("confluence"));
        assert_eq!(value["results"][1]["id"].as_str(), Some("321"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn atlassian_search_handler_rejects_bad_params_and_runs_valid_call() {
        let server = JiraiyaServer::new();
        let err = server
            .atlassian_search(Parameters(params("  ")))
            .await
            .unwrap_err();
        assert!(err.message.contains("must not be empty"), "{}", err.message);

        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": []
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let _home = guard.set_credentials(&mock.uri());

        let result = server
            .atlassian_search(Parameters(AtlassianSearchParams {
                sources: Some(vec!["confluence".to_string()]),
                ..params("nothing")
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = result.content[0].as_text().unwrap().text.as_str();
        assert!(text.contains("returned: 0"), "{text}");
    }
}
