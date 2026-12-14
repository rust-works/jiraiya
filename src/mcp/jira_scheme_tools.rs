//! MCP tool handlers for the schemes of company-managed JIRA Cloud projects
//! (read-only).
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` for the workflow scheme listing, matching the CLI.
const fn default_limit() -> u32 {
    50
}

/// Parameters for the `jira_project_schemes` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraProjectSchemesParams {
    /// Project key or numeric ID (e.g. `"PROJ"` or `"10000"`).
    pub project: String,
}

/// Parameters for the `jira_workflow_scheme_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeListParams {
    /// Maximum number of schemes to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit")]
    pub limit: u32,
}

/// Parameters for the `jira_workflow_scheme_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowSchemeGetParams {
    /// Numeric workflow scheme ID (e.g. `10000`, from
    /// `jira_workflow_scheme_list` or `jira_project_schemes`).
    pub scheme_id: u64,
}

async fn project_schemes_yaml(
    client: &AtlassianClient,
    params: &JiraProjectSchemesParams,
) -> Result<String> {
    let result = client.get_jira_project_schemes(&params.project).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira project schemes as YAML")
}

async fn workflow_scheme_list_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeListParams,
) -> Result<String> {
    let result = client.list_jira_workflow_schemes(params.limit).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira workflow schemes as YAML")
}

async fn workflow_scheme_get_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowSchemeGetParams,
) -> Result<String> {
    let result = client.get_jira_workflow_scheme(params.scheme_id).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira workflow scheme as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_scheme_tool_router` fn.
#[tool_router(router = jira_scheme_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: show the schemes a company-managed project uses.
    #[tool(
        description = "Show the schemes a company-managed JIRA Cloud project uses, by ID and \
                       name: workflow, issue type, issue type screen, field, permission, \
                       notification and issue security schemes, and each issue type's workflow and create, edit \
                       and view screens (`project: \"PROJ\"`). A team-managed project has none \
                       of these and is refused; use `jira_project_read` and `jira_workflow_get` \
                       for one. `notes` says why a scheme is absent. Requires Administer Jira \
                       permission. Jira Cloud only. Returns YAML. Mirrors `jiraiya jira project \
                       schemes`.",
        annotations(
            title = "Get Jira project schemes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_schemes(
        &self,
        Parameters(params): Parameters<JiraProjectSchemesParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = project_schemes_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list JIRA Cloud workflow schemes.
    #[tool(
        description = "List the workflow schemes of company-managed JIRA Cloud projects, each \
                       with its default workflow and issue type ID to workflow mappings \
                       (e.g. `limit: 50`; `0` for unlimited). Use `jira_workflow_scheme_get` \
                       to name one scheme's issue types, and `jira_project_schemes` for the \
                       scheme a project uses. Requires Administer Jira permission. Jira Cloud \
                       only. Returns YAML. Mirrors `jiraiya jira workflow-scheme list`.",
        annotations(
            title = "List Jira workflow schemes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_list(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = workflow_scheme_list_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one JIRA Cloud workflow scheme.
    #[tool(
        description = "Read one JIRA Cloud workflow scheme: its default workflow, the issue \
                       types mapped to other workflows (with workflow IDs and names), scope and \
                       version (`scheme_id: 10000`). Issue types not listed use the default \
                       workflow; `jira_workflow_get` reads a workflow. Requires Administer Jira \
                       permission. Jira Cloud only. Returns YAML. Mirrors `jiraiya jira \
                       workflow-scheme show`.",
        annotations(
            title = "Get Jira workflow scheme",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_scheme_get(
        &self,
        Parameters(params): Parameters<JiraWorkflowSchemeGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = workflow_scheme_get_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_scheme::tests::mount_resolution;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;

    #[tokio::test]
    async fn the_tools_return_yaml() {
        let server = MockServer::start().await;
        mount_resolution(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflowscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": [{ "id": 500, "name": "Shared" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetype"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@example.com", "tok").unwrap();

        let yaml = project_schemes_yaml(
            &client,
            &JiraProjectSchemesParams {
                project: "PROJ".to_string(),
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("project_key: PROJ"), "{yaml}");
        assert!(yaml.contains("name: PROJ workflows"), "{yaml}");

        let params: JiraWorkflowSchemeListParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(params.limit, 50);
        let yaml = workflow_scheme_list_yaml(&client, &params).await.unwrap();
        assert!(yaml.contains("name: Shared"), "{yaml}");

        let yaml =
            workflow_scheme_get_yaml(&client, &JiraWorkflowSchemeGetParams { scheme_id: 500 })
                .await
                .unwrap();
        assert!(yaml.contains("name: Bug flow"), "{yaml}");
    }

    #[tokio::test]
    async fn the_tool_handlers_use_the_configured_site() {
        let server = MockServer::start().await;
        mount_resolution(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflowscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "values": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetype"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");
        let mcp = JiraiyaServer::new();

        let project = JiraProjectSchemesParams {
            project: "PROJ".to_string(),
        };
        let shown = mcp.jira_project_schemes(Parameters(project)).await;
        assert!(shown.is_ok(), "{shown:?}");
        let list = JiraWorkflowSchemeListParams { limit: 0 };
        let shown = mcp.jira_workflow_scheme_list(Parameters(list)).await;
        assert!(shown.is_ok(), "{shown:?}");
        let get = JiraWorkflowSchemeGetParams { scheme_id: 500 };
        let shown = mcp.jira_workflow_scheme_get(Parameters(get)).await;
        assert!(shown.is_ok(), "{shown:?}");
    }
}
