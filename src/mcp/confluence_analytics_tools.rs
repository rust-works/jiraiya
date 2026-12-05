//! MCP tool handlers for Confluence page analytics.
//!
//! `confluence_views` and `confluence_stale_pages` mirror
//! `jiraiya confluence views` and `stale`. Both only read.

use anyhow::Result;
use clap::ValueEnum;
use jiff::civil::Date;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::atlassian::confluence_api::{
    parse_views_date, ConfluenceApi, StaleQuery, StaleType, DEFAULT_SCAN_LIMIT, DEFAULT_STALE_DAYS,
    DEFAULT_STALE_LIMIT,
};
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;

/// Parameters for the `confluence_views` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceViewsParams {
    /// Page or blog post IDs, at least one.
    pub ids: Vec<String>,
    /// Count views from the start of this date (`YYYY-MM-DD`, UTC) instead of
    /// every view Confluence holds.
    #[serde(default)]
    pub from: Option<String>,
}

/// Parameters for the `confluence_stale_pages` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceStalePagesParams {
    /// Pages not changed in this many days are stale. Defaults to 180.
    #[serde(default)]
    pub days: Option<u32>,
    /// Only the space with this key.
    #[serde(default)]
    pub space: Option<String>,
    /// Only what is below this page or folder ID, at any depth.
    #[serde(default)]
    pub under: Option<String>,
    /// Content types to look through: `page` and/or `blogpost`. Defaults to
    /// pages.
    #[serde(default, rename = "type")]
    pub types: Option<Vec<String>>,
    /// Only pages viewed at most this many times.
    #[serde(default)]
    pub max_views: Option<u64>,
    /// Count views from the start of this date (`YYYY-MM-DD`, UTC) instead of
    /// every view Confluence holds.
    #[serde(default)]
    pub views_from: Option<String>,
    /// Maximum number of pages to list, 0 for no bound. Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Maximum number of stale pages whose views are read, oldest first, 0 for
    /// no bound. Each costs one request, and each page listed with views one
    /// more. Defaults to 500.
    #[serde(default)]
    pub scan_limit: Option<u32>,
}

/// A date parameter; a blank one counts as absent, as MCP clients often send
/// "" for an optional parameter they do not mean to use.
fn date_param(name: &str, value: Option<&str>) -> Result<Option<Date>, McpError> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(parse_views_date)
        .transpose()
        .map_err(|message| McpError::invalid_params(format!("`{name}`: {message}"), None))
}

impl ConfluenceStalePagesParams {
    /// The parameters as a [`StaleQuery`].
    fn query(&self) -> Result<StaleQuery, McpError> {
        let types = self
            .types
            .iter()
            .flatten()
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                StaleType::from_str(value, false).map_err(|_| {
                    McpError::invalid_params(
                        format!("`type`: {value:?} is not \"page\" or \"blogpost\""),
                        None,
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(StaleQuery {
            days: self.days.unwrap_or(DEFAULT_STALE_DAYS),
            space: self.space.clone(),
            under: self.under.clone(),
            types,
            max_views: self.max_views,
            views_from: date_param("views_from", self.views_from.as_deref())?,
            limit: self.limit.unwrap_or(DEFAULT_STALE_LIMIT),
            scan_limit: self.scan_limit.unwrap_or(DEFAULT_SCAN_LIMIT),
        })
    }
}

/// Builds the YAML output of the `confluence_views` tool.
async fn views_yaml(ids: &[String], from: Option<Date>) -> Result<String> {
    let (client, _url) = create_client()?;
    to_yaml(&ConfluenceApi::new(client).content_views(ids, from).await?)
}

/// Builds the YAML output of the `confluence_stale_pages` tool.
async fn stale_yaml(query: &StaleQuery) -> Result<String> {
    let (client, _url) = create_client()?;
    to_yaml(&ConfluenceApi::new(client).find_stale(query).await?)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_analytics_tool_router` fn.
#[tool_router(router = confluence_analytics_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: read the view counts of Confluence pages and blog posts.
    #[tool(
        description = "Read how often Confluence pages or blog posts were viewed: for each of \
                       `ids`, its total `views` and its number of distinct `viewers`, as counts \
                       (nobody is named). `from` (`YYYY-MM-DD`) counts from the start of that \
                       date, UTC, instead of every view. Returns YAML: `from` when given, then \
                       `results` in the order asked. An ID without counts, such as a draft's or \
                       one you cannot view, fails the call. Confluence Cloud \
                       only, and page analytics needs a paid Confluence plan. Use \
                       `confluence_stale_pages` to find pages nobody maintains. \
                       Mirrors `jiraiya confluence views`.",
        annotations(
            title = "Read Confluence view counts",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_views(
        &self,
        Parameters(params): Parameters<ConfluenceViewsParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.ids.is_empty() {
            return Err(McpError::invalid_params(
                "`ids` needs at least one page or blog post ID",
                None,
            ));
        }
        let from = date_param("from", params.from.as_deref())?;
        let yaml = views_yaml(&params.ids, from).await.map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: find stale Confluence pages and their view counts.
    #[tool(
        description = "Find Confluence pages nobody has changed in `days` days (default 180), \
                       the oldest change first, each with its `views` and distinct `viewers`. \
                       `max_views` keeps only pages viewed at most that often (e.g. `0` for \
                       never viewed), counted from `views_from` (`YYYY-MM-DD`, UTC) when given. \
                       `space` or `under` (a page or folder ID) narrows the search; \
                       `type: [\"page\", \"blogpost\"]` takes blog posts too (which `under` \
                       never holds). Views are read one page at a time, for at most \
                       `scan_limit` stale pages (default 500, 0 for no bound), and at most \
                       `limit` pages are listed (default 25, 0 for no bound). Returns YAML: the \
                       `cql` used, `results` (`id`, `title`, `type`, `space_key`, `url`, \
                       `last_modified`, `views`, `viewers`), `total` (listed), `examined`, \
                       `stale_total` (all stale pages, before the view filter), `has_more` \
                       (some were left unexamined) and `skipped` (IDs without view counts). \
                       Nothing is changed. Confluence Cloud only, and page analytics needs a \
                       paid Confluence plan. Mirrors `jiraiya confluence stale`.",
        annotations(
            title = "Find stale Confluence pages",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_stale_pages(
        &self,
        Parameters(params): Parameters<ConfluenceStalePagesParams>,
    ) -> Result<CallToolResult, McpError> {
        let query = params.query()?;
        let yaml = stale_yaml(&query).await.map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    fn views_params(ids: &[&str], from: Option<&str>) -> Parameters<ConfluenceViewsParams> {
        Parameters(ConfluenceViewsParams {
            ids: ids.iter().map(ToString::to_string).collect(),
            from: from.map(str::to_string),
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn views_returns_the_counts_as_yaml() {
        let server = MockServer::start().await;
        for (segment, count) in [("views", 9), ("viewers", 4)] {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/wiki/rest/api/analytics/content/10/{segment}"
                )))
                .and(query_param("fromDate", "2026-01-01T00:00:00Z"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": count})))
                .expect(1)
                .mount(&server)
                .await;
        }
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .confluence_views(views_params(&["10"], Some("2026-01-01")))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "---\nfrom: 2026-01-01\nresults:\n  - id: \"10\"\n    views: 9\n    viewers: 4"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_pages_returns_the_report_as_yaml() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/search"))
            .and(query_param(
                "cql",
                "type = \"blogpost\" AND lastmodified < now(\"-90d\") AND space = \"ENG\" \
                 ORDER BY lastmodified asc",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"content": {"id": "7", "type": "blogpost", "title": "Old"}}],
                "totalSize": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/analytics/content/7/views"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 0})))
            .expect(1)
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .confluence_stale_pages(Parameters(ConfluenceStalePagesParams {
                days: Some(90),
                space: Some("ENG".to_string()),
                under: Some(String::new()),
                types: Some(vec!["blogpost".to_string(), String::new()]),
                max_views: Some(0),
                views_from: Some(" ".to_string()),
                ..ConfluenceStalePagesParams::default()
            }))
            .await
            .unwrap();
        let value: serde_json::Value = serde_norway::from_str(&text(&result)).unwrap();
        assert_eq!(value["total"], 1);
        assert_eq!(value["has_more"], false);
        assert_eq!(value["results"][0]["id"], "7");
        assert_eq!(value["results"][0]["viewers"], 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bad_arguments_are_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let mcp = JiraiyaServer::new();
        for params in [views_params(&[], None), views_params(&["1"], Some("today"))] {
            mcp.confluence_views(params).await.unwrap_err();
        }
        for params in [
            ConfluenceStalePagesParams {
                types: Some(vec!["folder".to_string()]),
                ..ConfluenceStalePagesParams::default()
            },
            ConfluenceStalePagesParams {
                views_from: Some("2026-02-30".to_string()),
                ..ConfluenceStalePagesParams::default()
            },
        ] {
            mcp.confluence_stale_pages(Parameters(params))
                .await
                .unwrap_err();
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn api_failures_are_tool_errors() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let mcp = JiraiyaServer::new();
        mcp.confluence_views(views_params(&["1"], None))
            .await
            .unwrap_err();
        mcp.confluence_stale_pages(Parameters(ConfluenceStalePagesParams::default()))
            .await
            .unwrap_err();
    }
}
