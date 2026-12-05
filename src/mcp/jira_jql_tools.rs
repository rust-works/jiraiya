//! MCP tool handlers that help write JQL: checking a query, and listing the
//! fields, functions and values it can name.
//!
//! As in [`super::jira_tools`], each tool is a thin handler that builds a
//! client with `create_client` and delegates to a `*_yaml` helper, which
//! takes the client directly so tests can point it at a `wiremock` server.

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jql_reference::JqlField;
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` of `jira_jql_fields`.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_jql_check` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JqlCheckParams {
    /// The JQL query to check.
    pub jql: String,
}

/// Parameters for the `jira_jql_fields` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JqlFieldsParams {
    /// Only fields containing this text, in how a query writes them or in
    /// their names (any case).
    #[serde(default)]
    pub search: Option<String>,
    /// Maximum number of fields to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_jql_functions` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JqlFunctionsParams {
    /// Only functions containing this text, in how a query writes them or in
    /// their names (any case).
    #[serde(default)]
    pub search: Option<String>,
}

/// Parameters for the `jira_jql_suggest` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JqlSuggestParams {
    /// The field, as a query writes it (see `jira_jql_fields`), e.g. `status`.
    pub field: String,
    /// Only values matching this text, as Jira matches it: usually those
    /// starting with it.
    #[serde(default)]
    pub text: Option<String>,
}

/// The `jira_jql_fields` answer.
#[derive(Serialize)]
struct FieldsView {
    fields: Vec<JqlField>,
    total: usize,
    has_more: bool,
}

pub(crate) async fn jql_check_yaml(client: &AtlassianClient, jql: &str) -> Result<String> {
    let check = client.check_jql(jql).await?;
    serde_norway::to_string(&check).context("Failed to serialize the JQL check as YAML")
}

pub(crate) async fn jql_fields_yaml(
    client: &AtlassianClient,
    search: Option<&str>,
    limit: u32,
) -> Result<String> {
    let mut fields = client.get_jql_reference().await?.fields;
    if let Some(search) = search {
        fields.retain(|field| field.matches(search));
    }
    let total = fields.len();
    if limit != 0 {
        fields.truncate(limit as usize);
    }
    let view = FieldsView {
        has_more: fields.len() < total,
        fields,
        total,
    };
    serde_norway::to_string(&view).context("Failed to serialize JQL fields as YAML")
}

pub(crate) async fn jql_functions_yaml(
    client: &AtlassianClient,
    search: Option<&str>,
) -> Result<String> {
    let mut functions = client.get_jql_reference().await?.functions;
    if let Some(search) = search {
        functions.retain(|function| function.matches(search));
    }
    serde_norway::to_string(&functions).context("Failed to serialize JQL functions as YAML")
}

pub(crate) async fn jql_suggest_yaml(
    client: &AtlassianClient,
    field: &str,
    text: Option<&str>,
) -> Result<String> {
    let suggestions = client.get_jql_suggestions(field, text).await?;
    serde_norway::to_string(&suggestions).context("Failed to serialize JQL suggestions as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_jql_tool_router` fn.
#[tool_router(router = jira_jql_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: check a JQL query.
    #[tool(
        description = "Check a JQL query with Jira's parser, without searching. Returns YAML: \
                       `query`, `valid`, `errors` (what `jira_search` would refuse it for: \
                       syntax, unknown fields, values or projects) and `warnings` (such as a \
                       user that does not exist, which a search does not report). An invalid \
                       query is a result with `valid: false`, not a tool error. Jira Cloud \
                       only. Mirrors `jiraiya jira jql check`.",
        annotations(
            title = "Check a JQL query",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_jql_check(
        &self,
        Parameters(params): Parameters<JqlCheckParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            jql_check_yaml(&client, &params.jql).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the fields JQL can name.
    #[tool(
        description = "List the fields a JQL query can name: `value` (as a query writes it), \
                       `display_name`, `types`, `operators`, `orderable`, `searchable`, \
                       `suggestions` (Jira says `jira_jql_suggest` has values for it) and \
                       `deprecated`, with `custom_field_id` for custom fields. `search` narrows \
                       them. Returns YAML: `fields`, `total` (how many match) and `has_more` \
                       (the limit cut the list). `jira_field_list` gives field IDs for writing \
                       issues instead. Mirrors `jiraiya jira jql fields`.",
        annotations(
            title = "List JQL fields",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_jql_fields(
        &self,
        Parameters(params): Parameters<JqlFieldsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            jql_fields_yaml(&client, params.search.as_deref(), params.limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the functions JQL can call.
    #[tool(
        description = "List the functions a JQL query can call, such as `currentUser()`: \
                       `value` (as a query writes it), `display_name`, `is_list` (use with \
                       `in` / `not in`) and the `types` it returns. `search` narrows them. \
                       Returns YAML. Mirrors `jiraiya jira jql functions`.",
        annotations(
            title = "List JQL functions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_jql_functions(
        &self,
        Parameters(params): Parameters<JqlFunctionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            jql_functions_yaml(&client, params.search.as_deref()).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: suggest values for a JQL field.
    #[tool(
        description = "Suggest values for a field in a JQL query, such as `status`, `labels` or \
                       `assignee`. Returns YAML: each `value` (as a query writes it, quoted \
                       where needed; for a field that holds people an account ID, or a user \
                       name on Server and Data Center) and its `display_name`. Jira Cloud \
                       gives 15 at most and does not say whether there are others: narrow \
                       them with `text`. An empty list means that nothing matches `text`, or \
                       that Jira does not know the field or has no values for it. Mirrors \
                       `jiraiya jira jql suggest`.",
        annotations(
            title = "Suggest JQL values",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_jql_suggest(
        &self,
        Parameters(params): Parameters<JqlSuggestParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            jql_suggest_yaml(&client, &params.field, params.text.as_deref()).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::jql_check::test_support::mount_jql_check;
    use crate::atlassian::jql_reference::test_support::{mount_reference, mount_suggestions};
    use wiremock::MockServer;

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn an_invalid_query_is_a_result() {
        let server = MockServer::start().await;
        mount_jql_check(&server, &["No field."], &[]).await;
        let yaml = jql_check_yaml(&mock_client(&server.uri()), "a = 1")
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "query: a = 1\nvalid: false\nerrors:\n- No field.\nwarnings: []\n"
        );
    }

    #[tokio::test]
    async fn fields_are_searched_and_cut_at_the_limit() {
        for (search, limit, expected) in [
            (None, 1, "total: 2\nhas_more: true"),
            (None, 2, "total: 2\nhas_more: false"),
            (None, 0, "total: 2\nhas_more: false"),
            (Some("story"), 50, "total: 1\nhas_more: false"),
        ] {
            let server = MockServer::start().await;
            mount_reference(&server).await;
            let yaml = jql_fields_yaml(&mock_client(&server.uri()), search, limit)
                .await
                .unwrap();
            assert!(yaml.contains(expected), "{limit} {yaml}");
        }
    }

    #[tokio::test]
    async fn functions_are_searched() {
        let server = MockServer::start().await;
        mount_reference(&server).await;
        let yaml = jql_functions_yaml(&mock_client(&server.uri()), Some("sprint"))
            .await
            .unwrap();
        assert!(yaml.contains("openSprints()"), "{yaml}");
        assert!(yaml.contains("is_list: true"), "{yaml}");
        assert!(!yaml.contains("currentUser"), "{yaml}");
    }

    #[tokio::test]
    async fn suggestions_are_returned_as_yaml() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": "Done", "displayName": "<b>Do</b>ne"}]),
        )
        .await;
        let yaml = jql_suggest_yaml(&mock_client(&server.uri()), "status", Some("Do"))
            .await
            .unwrap();
        assert_eq!(yaml, "- value: Done\n  display_name: Done\n");
    }

    #[test]
    fn the_fields_limit_defaults_to_50() {
        let params: JqlFieldsParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(params.limit, 50);
    }

    #[tokio::test]
    async fn api_errors_fail_each_helper() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        assert!(jql_check_yaml(&client, "a = 1").await.is_err());
        assert!(jql_fields_yaml(&client, None, 0).await.is_err());
        assert!(jql_functions_yaml(&client, None).await.is_err());
        assert!(jql_suggest_yaml(&client, "status", None).await.is_err());
    }

    /// Drives the tool handlers, which read their credentials from the
    /// environment.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn the_handlers_return_success() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        mount_jql_check(&server, &[], &[]).await;
        let check = srv
            .jira_jql_check(Parameters(JqlCheckParams {
                jql: "a = 1".to_string(),
            }))
            .await
            .unwrap();
        server.reset().await;
        mount_reference(&server).await;
        let fields = srv
            .jira_jql_fields(Parameters(JqlFieldsParams {
                search: None,
                limit: 50,
            }))
            .await
            .unwrap();
        server.reset().await;
        mount_reference(&server).await;
        let functions = srv
            .jira_jql_functions(Parameters(JqlFunctionsParams { search: None }))
            .await
            .unwrap();
        mount_suggestions(&server, serde_json::json!([])).await;
        let suggestions = srv
            .jira_jql_suggest(Parameters(JqlSuggestParams {
                field: "status".to_string(),
                text: None,
            }))
            .await
            .unwrap();
        for result in [check, fields, functions, suggestions] {
            assert!(!result.is_error.unwrap_or(false));
        }
    }
}
