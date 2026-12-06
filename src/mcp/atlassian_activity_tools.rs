//! MCP tool handler for the cross-product standup / user activity report
//! (rust-works/jiraiya#454).

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::atlassian::activity::{
    fetch_activity, ActivityOptions, DEFAULT_MCP_LIMIT, DEFAULT_SINCE,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::search::SearchSource;
use crate::cli::atlassian::helpers::create_client;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;

/// Parameters for the `atlassian_activity` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct AtlassianActivityParams {
    /// Start of the activity window: a relative duration (`30m`, `2h`, `1d`,
    /// `7d`, `2w`), a date (`YYYY-MM-DD`, midnight UTC), or an RFC 3339
    /// timestamp. Defaults to `1d` (last 24 hours).
    #[serde(default)]
    pub since: Option<String>,
    /// End of the activity window: same forms as `since`; a date-only
    /// `YYYY-MM-DD` is inclusive through end-of-day UTC (`23:59:59.999Z`).
    /// Defaults to now.
    #[serde(default)]
    pub until: Option<String>,
    /// Products to include, e.g. `["jira"]`, `["confluence"]` or `["jira",
    /// "confluence"]`. Comma-separated entries are also accepted. Defaults to
    /// both Jira and Confluence.
    #[serde(default)]
    pub sources: Option<Vec<String>>,
    /// Target Atlassian Cloud account ID (e.g.
    /// `"557058:00000000-0000-0000-0000-000000000000"`). Defaults to the
    /// authenticated user.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Optional Jira project key to scope Jira activity (e.g. `PROJ`). Cannot
    /// be used when Jira is excluded from `sources`.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional Confluence space key to scope Confluence activity (e.g. `ENG`).
    /// Cannot be used when Confluence is excluded from `sources`.
    #[serde(default)]
    pub space: Option<String>,
    /// Maximum number of items returned per section (`0` = unlimited). Defaults
    /// to `20`.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parsed, validated parameter values ready to drive [`fetch_activity`].
#[derive(Debug)]
struct ParsedActivityParams<'a> {
    since: Option<&'a str>,
    until: Option<&'a str>,
    sources: Vec<SearchSource>,
    account_id: Option<&'a str>,
    project: Option<&'a str>,
    space: Option<&'a str>,
    limit: u32,
}

impl<'a> ParsedActivityParams<'a> {
    fn parse(params: &'a AtlassianActivityParams) -> Result<Self> {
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
        let parsed = Self {
            since: params.since.as_deref().or(Some(DEFAULT_SINCE)),
            until: params.until.as_deref(),
            sources,
            account_id: params.account_id.as_deref(),
            project: params.project.as_deref(),
            space: params.space.as_deref(),
            limit: params.limit.unwrap_or(DEFAULT_MCP_LIMIT),
        };
        parsed.as_options().validate()?;
        Ok(parsed)
    }

    fn as_options(&self) -> ActivityOptions<'_> {
        ActivityOptions {
            since: self.since,
            until: self.until,
            sources: &self.sources,
            account_id: self.account_id,
            project: self.project,
            space: self.space,
            limit: self.limit,
        }
    }
}

#[allow(missing_docs)] // #[tool_router] generates a pub `atlassian_activity_tool_router` fn.
#[tool_router(router = atlassian_activity_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: generate a standup / user activity report across Jira and Confluence.
    #[tool(
        description = "Generate a standup / user activity report across Jira and Confluence in \
                       one call. Collects (1) Jira issues the user created or changed in the \
                       window, enriched with their changelog entries via bulk changelog fetch, \
                       (2) Jira worklogs the user logged in the window with summed \
                       `total_time_spent_seconds` and `total_time_spent`, and (3) Confluence \
                       pages, blog posts and comments the user contributed to that were modified \
                       in the window (note: Confluence CQL `contributor` matches any page the \
                       user ever edited whose last modification falls in the window). Example: \
                       `{\"since\": \"1d\"}` or `{\"since\": \"2026-12-01\", \"until\": \
                       \"2026-12-05\", \"project\": \"PROJ\"}`. If one product fails while both \
                       are queried, the other product's activity is still returned with a \
                       warning and `sources.<product>.error`. Cloud only (refused on \
                       Server/Data Center). Read-only. Output is YAML. Mirrors \
                       `jiraiya activity` (`jiraiya standup`).",
        annotations(
            title = "Get Jira and Confluence activity report",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn atlassian_activity(
        &self,
        Parameters(params): Parameters<AtlassianActivityParams>,
    ) -> Result<CallToolResult, McpError> {
        let parsed = ParsedActivityParams::parse(&params)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let (client, _instance_url) = create_client().map_err(tool_error)?;
        let yaml = run_atlassian_activity_parsed(&client, &parsed)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

/// Runs `atlassian_activity` against an injected `client` (testable seam).
async fn run_atlassian_activity_parsed(
    client: &AtlassianClient,
    parsed: &ParsedActivityParams<'_>,
) -> Result<String> {
    let report = fetch_activity(client, &parsed.as_options()).await?;
    serde_norway::to_string(&report).context("Failed to serialize activity report as YAML")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::blog_date;
    use jiff::Timestamp;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ALICE_ID: &str = "0123456789abcdef01234567";

    #[test]
    fn parses_valid_parameters_and_rejects_invalid_ones() {
        let _now = blog_date::fix_now("2026-11-30T12:00:00Z".parse::<Timestamp>().unwrap());
        let input = AtlassianActivityParams {
            since: Some("7d".to_string()),
            until: Some("2026-11-30".to_string()),
            sources: Some(vec!["jira, confluence".to_string(), "jira".to_string()]),
            account_id: Some(ALICE_ID.to_string()),
            project: Some("PROJ".to_string()),
            space: Some("ENG".to_string()),
            limit: Some(15),
        };
        let parsed = ParsedActivityParams::parse(&input).unwrap();
        assert_eq!(
            parsed.sources,
            [SearchSource::Jira, SearchSource::Confluence]
        );
        assert_eq!(parsed.limit, 15);
        assert_eq!(parsed.account_id, Some(ALICE_ID));

        let default_input = AtlassianActivityParams::default();
        let defaults = ParsedActivityParams::parse(&default_input).unwrap();
        assert_eq!(defaults.limit, DEFAULT_MCP_LIMIT);
        assert!(defaults.sources.is_empty());

        for bad in [
            AtlassianActivityParams {
                since: Some("bogus".to_string()),
                ..Default::default()
            },
            AtlassianActivityParams {
                sources: Some(vec!["trello".to_string()]),
                ..Default::default()
            },
            AtlassianActivityParams {
                account_id: Some("not-an-id".to_string()),
                ..Default::default()
            },
            AtlassianActivityParams {
                sources: Some(vec!["jira".to_string()]),
                space: Some("ENG".to_string()),
                ..Default::default()
            },
        ] {
            assert!(ParsedActivityParams::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn run_atlassian_activity_returns_yaml() {
        let _now = blog_date::fix_now("2026-11-30T12:00:00Z".parse::<Timestamp>().unwrap());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "content": {"id": "321", "type": "page", "title": "Standup", "space": {"key": "ENG"}},
                    "url": "/spaces/ENG/pages/321/Standup",
                    "lastModified": "2026-11-30T08:00:00.000Z"
                }],
                "_links": {"base": format!("{}/wiki", server.uri())}
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let p = AtlassianActivityParams {
            sources: Some(vec!["confluence".to_string()]),
            ..Default::default()
        };
        let parsed = ParsedActivityParams::parse(&p).unwrap();
        let yaml = run_atlassian_activity_parsed(&client, &parsed)
            .await
            .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["confluence_content"][0]["id"].as_str(), Some("321"));
        assert_eq!(value["total_time_spent"].as_str(), Some("0m"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn atlassian_activity_handler_rejects_bad_params_and_runs_valid_call() {
        let _now = blog_date::fix_now("2026-11-30T12:00:00Z".parse::<Timestamp>().unwrap());
        let server = JiraiyaServer::new();
        let err = server
            .atlassian_activity(Parameters(AtlassianActivityParams {
                since: Some("nope".to_string()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Invalid --since"), "{}", err.message);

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
            .atlassian_activity(Parameters(AtlassianActivityParams {
                sources: Some(vec!["confluence".to_string()]),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = result.content[0].as_text().unwrap().text.as_str();
        assert!(text.contains("total_time_spent: 0m"), "{text}");
    }
}
