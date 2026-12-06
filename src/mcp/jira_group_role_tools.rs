//! MCP tool handlers for JIRA Cloud groups and project roles (read-only).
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
use crate::atlassian::jira_group_role::GroupSelector;
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` for group search and group members, matching the CLI.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_group_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraGroupSearchParams {
    /// Substring to match anywhere in a group name, ignoring case. Omit to list
    /// groups.
    #[serde(default)]
    pub query: Option<String>,
    /// Maximum number of groups to return. `0` requests up to Jira's picker cap
    /// of 1000 (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_group_members` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraGroupMembersParams {
    /// Group name (from `jira_group_search`). Mutually exclusive with `group_id`.
    #[serde(default)]
    pub group: Option<String>,
    /// Immutable group ID (from `jira_group_search`). Mutually exclusive with `group`.
    #[serde(default)]
    pub group_id: Option<String>,
    /// Include inactive user accounts in the results (default `false`).
    #[serde(default)]
    pub include_inactive: bool,
    /// Maximum number of members to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_project_roles` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraProjectRolesParams {
    /// Project key or ID (e.g. `PROJ`). Mutually exclusive with `global: true`.
    #[serde(default)]
    pub project: Option<String>,
    /// List all global project roles across the site instead of one project's
    /// roles (requires Administer Jira). Mutually exclusive with `project`.
    #[serde(default)]
    pub global: bool,
}

/// Parameters for the `jira_project_role_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraProjectRoleGetParams {
    /// Project key or ID (e.g. `PROJ`).
    pub project: String,
    /// Numeric role ID or role name (matched ignoring case, e.g. `Developers`).
    pub role: String,
    /// Exclude inactive user accounts from the actors list (default `false`).
    #[serde(default)]
    pub exclude_inactive: bool,
}

pub(crate) async fn group_search_yaml(
    client: &AtlassianClient,
    params: &JiraGroupSearchParams,
) -> Result<String> {
    let result = client
        .search_jira_groups(params.query.as_deref(), params.limit)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira groups as YAML")
}

pub(crate) async fn group_members_yaml(
    client: &AtlassianClient,
    params: &JiraGroupMembersParams,
) -> Result<String> {
    let selector = match (&params.group, &params.group_id) {
        (Some(name), None) => GroupSelector::Name(name.clone()),
        (None, Some(id)) => GroupSelector::Id(id.clone()),
        _ => bail!("Pass either `group` or `group_id`, not both."),
    };
    let result = client
        .get_jira_group_members(&selector, params.include_inactive, params.limit)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira group members as YAML")
}

pub(crate) async fn project_roles_yaml(
    client: &AtlassianClient,
    params: &JiraProjectRolesParams,
) -> Result<String> {
    match (params.project.as_deref(), params.global) {
        (Some(project), false) => {
            let result = client.list_project_roles(project).await?;
            serde_norway::to_string(&result)
                .context("Failed to serialize Jira project roles as YAML")
        }
        (None, true) => {
            let result = client.list_global_roles().await?;
            serde_norway::to_string(&result)
                .context("Failed to serialize global Jira roles as YAML")
        }
        _ => bail!("Pass either `project` or `global: true`, not both."),
    }
}

pub(crate) async fn project_role_get_yaml(
    client: &AtlassianClient,
    params: &JiraProjectRoleGetParams,
) -> Result<String> {
    let result = client
        .resolve_project_role(&params.project, &params.role, params.exclude_inactive)
        .await?;
    serde_norway::to_string(&result).context("Failed to serialize Jira project role as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_group_role_tool_router` fn.
#[tool_router(router = jira_group_role_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: search or list JIRA Cloud groups.
    #[tool(
        description = "Search or list JIRA Cloud groups by name, returning each group's `name` \
                       and `group_id` (for comment/worklog visibility, `jira_notify`, and filter \
                       shares). `query` matches substrings ignoring case; omit it to list groups. \
                       `limit` defaults to 50 (`0` requests up to 1000). Jira Cloud only. \
                       Returns YAML. Mirrors `jiraiya jira group search`.",
        annotations(
            title = "Search Jira groups",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_group_search(
        &self,
        Parameters(params): Parameters<JiraGroupSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = group_search_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list members of a JIRA Cloud group.
    #[tool(
        description = "List members of a JIRA Cloud group by `group` (name) or `group_id` (one \
                       required). Set `include_inactive: true` to include inactive users. \
                       `limit` defaults to 50 (`0` means unlimited). Requires Administer Jira \
                       permission. Jira Cloud only. Returns YAML. Mirrors \
                       `jiraiya jira group members`.",
        annotations(
            title = "List Jira group members",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_group_members(
        &self,
        Parameters(params): Parameters<JiraGroupMembersParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = group_members_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list a project's roles or all global project roles.
    #[tool(
        description = "List the project roles available in a JIRA Cloud `project` (each role's \
                       numeric `id` and `name`), or set `global: true` to list all global \
                       project roles (requires Administer Jira). Pass either `project` or \
                       `global: true`. Jira Cloud only. Returns YAML. Mirrors \
                       `jiraiya jira project roles`.",
        annotations(
            title = "List Jira project roles",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_roles(
        &self,
        Parameters(params): Parameters<JiraProjectRolesParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = project_roles_yaml(&client, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one project role's details and actors.
    #[tool(
        description = "Read one JIRA Cloud project role's details and actors (users and groups) \
                       in `project`. `role` may be a numeric role ID or a role name (matched \
                       ignoring case). Set `exclude_inactive: true` to omit inactive users. \
                       Jira Cloud only. Returns YAML. Mirrors `jiraiya jira project role`.",
        annotations(
            title = "Get Jira project role",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_role_get(
        &self,
        Parameters(params): Parameters<JiraProjectRoleGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _) = create_client().map_err(tool_error)?;
        let yaml = project_role_get_yaml(&client, &params)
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
    async fn group_search_yaml_returns_groups() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "groups": [{ "name": "developers", "groupId": "grp-1" }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let yaml = group_search_yaml(
            &client,
            &JiraGroupSearchParams {
                query: Some("dev".to_string()),
                limit: 50,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: developers"));
        assert!(yaml.contains("group_id: grp-1"));
    }

    #[tokio::test]
    async fn group_members_yaml_validates_selector_and_returns_members() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 1,
                "isLast": true,
                "values": [{
                    "accountId": "acc-1",
                    "displayName": "Alice",
                    "active": true
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let err = group_members_yaml(
            &client,
            &JiraGroupMembersParams {
                group: None,
                group_id: None,
                include_inactive: false,
                limit: 50,
            },
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Pass either `group` or `group_id`"));

        let yaml = group_members_yaml(
            &client,
            &JiraGroupMembersParams {
                group: Some("developers".to_string()),
                group_id: None,
                include_inactive: false,
                limit: 50,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("account_id: acc-1"));

        let yaml_by_id = group_members_yaml(
            &client,
            &JiraGroupMembersParams {
                group: None,
                group_id: Some("grp-1".to_string()),
                include_inactive: true,
                limit: 50,
            },
        )
        .await
        .unwrap();
        assert!(yaml_by_id.contains("group_id: grp-1"));
    }

    #[tokio::test]
    async fn project_roles_yaml_handles_project_global_and_validation() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Developers": "https://example.atlassian.net/rest/api/3/project/10000/role/10002"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/role"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 10001, "name": "Administrators" }
            ])))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();

        let proj_yaml = project_roles_yaml(
            &client,
            &JiraProjectRolesParams {
                project: Some("PROJ".to_string()),
                global: false,
            },
        )
        .await
        .unwrap();
        assert!(proj_yaml.contains("name: Developers"));

        let global_yaml = project_roles_yaml(
            &client,
            &JiraProjectRolesParams {
                project: None,
                global: true,
            },
        )
        .await
        .unwrap();
        assert!(global_yaml.contains("name: Administrators"));

        assert!(project_roles_yaml(
            &client,
            &JiraProjectRolesParams {
                project: Some("PROJ".to_string()),
                global: true,
            },
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn project_role_get_yaml_returns_role_and_actors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/role/10002"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 10002,
                "name": "Developers",
                "actors": [{
                    "displayName": "Alice",
                    "type": "atlassian-user-role-actor",
                    "actorUser": { "accountId": "acc-1" }
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let yaml = project_role_get_yaml(
            &client,
            &JiraProjectRoleGetParams {
                project: "PROJ".to_string(),
                role: "10002".to_string(),
                exclude_inactive: false,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: Developers"));
        assert!(yaml.contains("account_id: acc-1"));
    }
}
