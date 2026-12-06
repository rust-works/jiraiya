//! MCP tool handlers for JIRA Cloud dashboards.
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_dashboard::DashboardListScope;
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` of `jira_dashboard_list`, matching `jira dashboard list`.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_dashboard_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DashboardListParams {
    /// Lists only the dashboards you own. Cannot be combined with the other
    /// selectors.
    #[serde(default)]
    pub mine: bool,
    /// Lists only your favourite dashboards. Cannot be combined with the
    /// other selectors.
    #[serde(default)]
    pub favourite: bool,
    /// Lists dashboards whose name contains this text.
    #[serde(default)]
    pub name: Option<String>,
    /// Lists dashboards owned by this account ID (from `jira_user_search`).
    #[serde(default)]
    pub owner_account_id: Option<String>,
    /// Maximum number of dashboards to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_dashboard_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DashboardGetParams {
    /// Dashboard ID (from `jira_dashboard_list`).
    pub dashboard_id: String,
}

/// Parameters for the `jira_dashboard_gadgets` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DashboardGadgetsParams {
    /// Dashboard ID (from `jira_dashboard_list`).
    pub dashboard_id: String,
}

/// The listing `params` asks for, or an error when it names more than one.
fn dashboard_list_scope(params: &DashboardListParams) -> Result<DashboardListScope> {
    let narrowed = params.name.is_some() || params.owner_account_id.is_some();
    match (params.mine, params.favourite, narrowed) {
        (true, false, false) => Ok(DashboardListScope::Mine),
        (false, true, false) => Ok(DashboardListScope::Favourite),
        (false, false, _) => Ok(DashboardListScope::Search {
            name: params.name.clone(),
            owner_account_id: params.owner_account_id.clone(),
        }),
        _ => Err(anyhow!(
            "Choose one of `mine`, `favourite`, or `name`/`owner_account_id`."
        )),
    }
}

pub(crate) async fn dashboard_list_yaml(
    client: &AtlassianClient,
    params: &DashboardListParams,
) -> Result<String> {
    let scope = dashboard_list_scope(params)?;
    let dashboards = client.get_dashboards(&scope, params.limit).await?;
    serde_norway::to_string(&dashboards).context("Failed to serialize dashboards as YAML")
}

pub(crate) async fn dashboard_get_yaml(
    client: &AtlassianClient,
    dashboard_id: &str,
) -> Result<String> {
    let dashboard = client.get_dashboard(dashboard_id).await?;
    serde_norway::to_string(&dashboard).context("Failed to serialize dashboard as YAML")
}

pub(crate) async fn dashboard_gadgets_yaml(
    client: &AtlassianClient,
    dashboard_id: &str,
) -> Result<String> {
    let gadgets = client.get_dashboard_gadgets(dashboard_id).await?;
    serde_norway::to_string(&gadgets).context("Failed to serialize dashboard gadgets as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_dashboard_tool_router` fn.
#[tool_router(router = jira_dashboard_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list or search JIRA Cloud dashboards.
    #[tool(
        description = "List or search JIRA Cloud dashboards. By default every dashboard visible \
                       to you, narrowed by `name` (text the name contains) and/or \
                       `owner_account_id`; or `mine: true` for the dashboards you own, or \
                       `favourite: true` for your favourites (one of the three). `limit` \
                       defaults to 50; `0` means unlimited. Returns YAML. Mirrors \
                       `jiraiya jira dashboard list`.",
        annotations(
            title = "List Jira dashboards",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_dashboard_list(
        &self,
        Parameters(params): Parameters<DashboardListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            dashboard_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: get one JIRA Cloud dashboard with its gadgets.
    #[tool(
        description = "Get one JIRA Cloud dashboard by `dashboard_id`: name, description, owner, \
                       whether it is a favourite, popularity, its URL, who it is shared with, \
                       who else can edit it, and its gadgets (ID, title, position, colour, \
                       module key and URI). Returns YAML. Mirrors `jiraiya jira dashboard show`.",
        annotations(
            title = "Get Jira dashboard",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_dashboard_get(
        &self,
        Parameters(params): Parameters<DashboardGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            dashboard_get_yaml(&client, &params.dashboard_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list gadgets on one JIRA Cloud dashboard.
    #[tool(
        description = "List the gadgets placed on a JIRA Cloud dashboard by `dashboard_id`: \
                       ID, title, grid position (row and column), colour, module key and URI. \
                       Returns YAML. Mirrors `jiraiya jira dashboard gadgets`.",
        annotations(
            title = "List Jira dashboard gadgets",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_dashboard_gadgets(
        &self,
        Parameters(params): Parameters<DashboardGadgetsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            dashboard_gadgets_yaml(&client, &params.dashboard_id).await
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
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn list_params(value: serde_json::Value) -> DashboardListParams {
        serde_json::from_value(value).unwrap()
    }

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    #[test]
    fn dashboard_list_scope_checks_combinations() {
        assert_eq!(
            dashboard_list_scope(&list_params(json!({"mine": true}))).unwrap(),
            DashboardListScope::Mine
        );
        assert_eq!(
            dashboard_list_scope(&list_params(json!({"favourite": true}))).unwrap(),
            DashboardListScope::Favourite
        );
        assert_eq!(
            dashboard_list_scope(&list_params(json!({"name": "Ops"}))).unwrap(),
            DashboardListScope::Search {
                name: Some("Ops".into()),
                owner_account_id: None,
            }
        );
        assert!(
            dashboard_list_scope(&list_params(json!({"mine": true, "favourite": true}))).is_err()
        );
        assert!(dashboard_list_scope(&list_params(json!({"mine": true, "name": "Ops"}))).is_err());
        assert!(dashboard_list_scope(&list_params(
            json!({"favourite": true, "owner_account_id": "a"})
        ))
        .is_err());
    }

    #[tokio::test]
    async fn helpers_return_yaml_and_propagate_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/search"))
            .and(query_param("dashboardName", "Team"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": [{"id": "10000", "name": "Team Board"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10000",
                "name": "Team Board"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000/gadget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "gadgets": [{"id": 101, "title": "Assigned to Me"}]
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Missing"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server);
        let list_yaml = dashboard_list_yaml(&client, &list_params(json!({"name": "Team"})))
            .await
            .unwrap();
        assert!(list_yaml.contains("Team Board"));

        let get_yaml = dashboard_get_yaml(&client, "10000").await.unwrap();
        assert!(get_yaml.contains("Team Board"));
        assert!(get_yaml.contains("Assigned to Me"));

        let gadgets_yaml = dashboard_gadgets_yaml(&client, "10000").await.unwrap();
        assert!(gadgets_yaml.contains("Assigned to Me"));

        assert!(dashboard_get_yaml(&client, "404").await.is_err());
    }

    #[tokio::test]
    async fn tool_handlers_execute_against_mock_server() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 1,
                "dashboards": [{"id": "10000", "name": "My Dashboard"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10000",
                "name": "My Dashboard"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000/gadget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "gadgets": [{"id": 5, "title": "Intro"}]
            })))
            .expect(2)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let s = JiraiyaServer::new();

        let r = s
            .jira_dashboard_list(Parameters(list_params(json!({"mine": true}))))
            .await
            .unwrap();
        assert!(r.content[0]
            .as_text()
            .unwrap()
            .text
            .contains("My Dashboard"));

        let r = s
            .jira_dashboard_get(Parameters(DashboardGetParams {
                dashboard_id: "10000".into(),
            }))
            .await
            .unwrap();
        assert!(r.content[0].as_text().unwrap().text.contains("Intro"));

        let r = s
            .jira_dashboard_gadgets(Parameters(DashboardGadgetsParams {
                dashboard_id: "10000".into(),
            }))
            .await
            .unwrap();
        assert!(r.content[0].as_text().unwrap().text.contains("Intro"));
    }
}
