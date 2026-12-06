//! MCP tool handlers for JIRA Cloud workflows and screens (read-only).
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_workflow_screen::{
    ScreenListOptions, ScreenScopeFilter, WorkflowListOptions, WorkflowScopeFilter,
    WorkflowSelector,
};
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` for workflow and screen listings, matching the CLI.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_workflow_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowListParams {
    /// Substring to match anywhere in a workflow name, ignoring case (e.g.
    /// `"Software"`). Omit to list workflows without a name filter.
    #[serde(default)]
    pub query: Option<String>,
    /// Project key or numeric ID (e.g. `"PROJ"` or `"10000"`) to restrict
    /// results to workflows associated with that project. Omit for all projects.
    #[serde(default)]
    pub project: Option<String>,
    /// Workflow scope filter: `"global"` (company-managed) or `"project"`
    /// (team-managed). Omit to include both scopes.
    #[serde(default)]
    pub scope: Option<String>,
    /// Filter by active state: `true` for active workflows only, `false` for
    /// inactive only. Omit to include both.
    #[serde(default)]
    pub active: Option<bool>,
    /// Expand transitions on every returned workflow (default `false`; prefer
    /// `jira_workflow_get` when inspecting one workflow's full transition graph).
    #[serde(default)]
    pub include_transitions: bool,
    /// Maximum number of workflows to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_workflow_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraWorkflowGetParams {
    /// Workflow name (e.g. `"jira"`) or entity UUID (from `jira_workflow_list`).
    /// Mutually exclusive with `project` / `issue_type`.
    #[serde(default)]
    pub workflow: Option<String>,
    /// Project key or numeric ID (e.g. `"PROJ"`). Must be paired with
    /// `issue_type` and omitted when `workflow` is set.
    #[serde(default)]
    pub project: Option<String>,
    /// Issue type ID or name in `project` (e.g. `"Task"` or `"10001"`). Must
    /// be paired with `project`.
    #[serde(default)]
    pub issue_type: Option<String>,
}

/// Parameters for the `jira_screen_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraScreenListParams {
    /// Substring to match anywhere in a screen name, ignoring case (e.g.
    /// `"Default"`). Omit to list screens without a name filter.
    #[serde(default)]
    pub query: Option<String>,
    /// Screen scope filter: `"global"`, `"project"`, or `"template"`. Omit to
    /// include all scopes.
    #[serde(default)]
    pub scope: Option<String>,
    /// Maximum number of screens to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_screen_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraScreenGetParams {
    /// Numeric screen ID (e.g. `1`, from `jira_screen_list`).
    pub screen_id: u64,
    /// Optional project key (e.g. `"PROJ"`) for project-admin permission checks
    /// (`projectKey`). Omit when calling with Administer Jira permission.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional tab numeric ID (e.g. `"10000"`) or tab name (e.g. `"Field Tab"`,
    /// matched ignoring case) to return only that tab. Omit to return all tabs.
    #[serde(default)]
    pub tab: Option<String>,
}

/// Parses the MCP `scope` string for workflow listing.
fn parse_workflow_scope(scope: Option<&str>) -> Result<Option<WorkflowScopeFilter>> {
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.eq_ignore_ascii_case("global") => Ok(Some(WorkflowScopeFilter::Global)),
        Some(s) if s.eq_ignore_ascii_case("project") => Ok(Some(WorkflowScopeFilter::Project)),
        Some(other) => {
            bail!("Invalid workflow scope {other:?}; expected \"global\" or \"project\".")
        }
    }
}

/// Parses the MCP `scope` string for screen listing.
fn parse_screen_scope(scope: Option<&str>) -> Result<Option<ScreenScopeFilter>> {
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.eq_ignore_ascii_case("global") => Ok(Some(ScreenScopeFilter::Global)),
        Some(s) if s.eq_ignore_ascii_case("project") => Ok(Some(ScreenScopeFilter::Project)),
        Some(s) if s.eq_ignore_ascii_case("template") => Ok(Some(ScreenScopeFilter::Template)),
        Some(other) => {
            bail!("Invalid screen scope {other:?}; expected \"global\", \"project\", or \"template\".")
        }
    }
}

pub(crate) async fn workflow_list_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowListParams,
) -> Result<String> {
    let options = WorkflowListOptions {
        query: params.query.clone(),
        project: params.project.clone(),
        scope: parse_workflow_scope(params.scope.as_deref())?,
        is_active: params.active,
        include_transitions: params.include_transitions,
        limit: params.limit,
    };
    let result = client.list_jira_workflows(&options).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira workflows as YAML")
}

pub(crate) async fn workflow_get_yaml(
    client: &AtlassianClient,
    params: &JiraWorkflowGetParams,
) -> Result<String> {
    let selector = match (&params.workflow, &params.project, &params.issue_type) {
        (Some(wf), None, None) => WorkflowSelector::NameOrId(wf.clone()),
        (None, Some(project), Some(issue_type)) => WorkflowSelector::ProjectAndIssueType {
            project: project.clone(),
            issue_type: issue_type.clone(),
        },
        _ => bail!("Pass either `workflow` or both `project` and `issue_type`."),
    };
    let result = client.get_jira_workflow(&selector).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira workflow as YAML")
}

pub(crate) async fn screen_list_yaml(
    client: &AtlassianClient,
    params: &JiraScreenListParams,
) -> Result<String> {
    let options = ScreenListOptions {
        query: params.query.clone(),
        scope: parse_screen_scope(params.scope.as_deref())?,
        limit: params.limit,
    };
    let result = client.list_jira_screens(&options).await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira screens as YAML")
}

pub(crate) async fn screen_get_yaml(
    client: &AtlassianClient,
    params: &JiraScreenGetParams,
) -> Result<String> {
    let result = client
        .get_jira_screen(
            params.screen_id,
            params.project.as_deref(),
            params.tab.as_deref(),
        )
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira screen as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_workflow_screen_tool_router` fn.
#[tool_router(router = jira_workflow_screen_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list or search JIRA Cloud workflows.
    #[tool(
        description = "List or search JIRA Cloud workflows by name (`query`), `project` (key, ID, \
                       or URL), `scope` (`\"global\"` or `\"project\"`), or `active` state \
                       (e.g. `project: \"PROJ\", scope: \"global\", limit: 50`). Set \
                       `include_transitions: true` to expand transitions on every result; prefer \
                       `jira_workflow_get` to inspect one workflow's full transition graph, and \
                       `jira_project_statuses` for a project's statuses without admin permissions. \
                       `limit` defaults to 50 (`0` for unlimited). Jira Cloud only. Returns YAML. \
                       Mirrors `jiraiya jira workflow list`.",
        annotations(
            title = "List Jira workflows",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_list(
        &self,
        Parameters(params): Parameters<JiraWorkflowListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = workflow_list_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one JIRA Cloud workflow's full graph.
    #[tool(
        description = "Read one JIRA Cloud workflow with its resolved statuses, transitions \
                       (`INITIAL`, `GLOBAL`, `DIRECTED`), transition screen IDs, and rule keys. \
                       Pass `workflow` (name like `\"jira\"` or UUID) OR both `project` (e.g. \
                       `\"PROJ\"`) and `issue_type` (e.g. `\"Task\"`). Use `jira_workflow_list` \
                       to discover workflows, and `jira_transition_list` for transitions currently \
                       available on a specific issue. Jira Cloud only. Returns YAML. Mirrors \
                       `jiraiya jira workflow show`.",
        annotations(
            title = "Get Jira workflow",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_workflow_get(
        &self,
        Parameters(params): Parameters<JiraWorkflowGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = workflow_get_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list or search JIRA Cloud screens.
    #[tool(
        description = "List or search JIRA Cloud screens by name (`query`, e.g. `\"Default\"`) \
                       or `scope` (`\"global\"`, `\"project\"`, or `\"template\"`). Use \
                       `jira_screen_get` to inspect one screen's tabs and fields, or \
                       `jira_project_create_meta` / `jira_edit_meta` for issue-level create/edit \
                       field metadata. `limit` defaults to 50 (`0` for unlimited). Requires \
                       Administer Jira permission. Jira Cloud only. Returns YAML. Mirrors \
                       `jiraiya jira screen list`.",
        annotations(
            title = "List Jira screens",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_list(
        &self,
        Parameters(params): Parameters<JiraScreenListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = screen_list_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one JIRA Cloud screen with its tabs and fields.
    #[tool(
        description = "Read one JIRA Cloud screen by numeric `screen_id` (e.g. `1`), returning \
                       its metadata, tabs, and ordered fields on each tab. Pass optional \
                       `project` (e.g. `\"PROJ\"`) for project-admin permission checks and \
                       optional `tab` (ID or name, e.g. `\"Field Tab\"`) to return one tab. Use \
                       `jira_screen_list` to discover screen IDs, and `jira_edit_meta` / \
                       `jira_project_create_meta` for allowed values on an issue. Jira Cloud only. \
                       Returns YAML. Mirrors `jiraiya jira screen show`.",
        annotations(
            title = "Get Jira screen",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_screen_get(
        &self,
        Parameters(params): Parameters<JiraScreenGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = screen_get_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn workflow_list_yaml_handles_scopes_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 1,
                "isLast": true,
                "statuses": [{ "id": "1", "name": "To Do", "statusReference": "s1" }],
                "values": [{
                    "id": "wf-1",
                    "name": "Default Workflow",
                    "statuses": [{ "statusReference": "s1" }]
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let yaml = workflow_list_yaml(
            &client,
            &JiraWorkflowListParams {
                query: Some("Default".to_string()),
                project: None,
                scope: Some("global".to_string()),
                active: Some(true),
                include_transitions: false,
                limit: 50,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: Default Workflow"));

        let yaml_proj = workflow_list_yaml(
            &client,
            &JiraWorkflowListParams {
                query: None,
                project: None,
                scope: Some("project".to_string()),
                active: None,
                include_transitions: false,
                limit: 50,
            },
        )
        .await
        .unwrap();
        assert!(yaml_proj.contains("total: 1"));

        let err = workflow_list_yaml(
            &client,
            &JiraWorkflowListParams {
                query: None,
                project: None,
                scope: Some("bogus".to_string()),
                active: None,
                include_transitions: false,
                limit: 50,
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Invalid workflow scope"));
    }

    #[tokio::test]
    async fn workflow_get_yaml_validates_selector_and_returns_workflow() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "key": "PROJ",
                "name": "Project",
                "projectTypeKey": "software",
                "issueTypes": [{ "id": "10001", "name": "Task", "subtask": false }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": [{ "id": "wf-1", "name": "jira" }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let err = workflow_get_yaml(
            &client,
            &JiraWorkflowGetParams {
                workflow: None,
                project: None,
                issue_type: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Pass either `workflow` or both `project` and `issue_type`"));

        let by_name = workflow_get_yaml(
            &client,
            &JiraWorkflowGetParams {
                workflow: Some("jira".to_string()),
                project: None,
                issue_type: None,
            },
        )
        .await
        .unwrap();
        assert!(by_name.contains("name: jira"));

        let by_pair = workflow_get_yaml(
            &client,
            &JiraWorkflowGetParams {
                workflow: None,
                project: Some("PROJ".to_string()),
                issue_type: Some("Task".to_string()),
            },
        )
        .await
        .unwrap();
        assert!(by_pair.contains("id: wf-1"));
    }

    #[tokio::test]
    async fn screen_list_yaml_handles_scopes_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 1,
                "isLast": true,
                "values": [{ "id": 1, "name": "Default Screen" }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        for scope in [None, Some("global"), Some("project"), Some("template")] {
            let yaml = screen_list_yaml(
                &client,
                &JiraScreenListParams {
                    query: None,
                    scope: scope.map(str::to_string),
                    limit: 50,
                },
            )
            .await
            .unwrap();
            assert!(yaml.contains("Default Screen"));
        }

        let err = screen_list_yaml(
            &client,
            &JiraScreenListParams {
                query: None,
                scope: Some("bad".to_string()),
                limit: 50,
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Invalid screen scope"));
    }

    #[tokio::test]
    async fn screen_get_yaml_returns_tabs_and_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 10, "name": "Field Tab" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs/10/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "summary", "name": "Summary" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{ "id": 1, "name": "Default Screen" }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let yaml = screen_get_yaml(
            &client,
            &JiraScreenGetParams {
                screen_id: 1,
                project: None,
                tab: None,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: Default Screen"));
        assert!(yaml.contains("name: Field Tab"));
        assert!(yaml.contains("id: summary"));
    }
}
