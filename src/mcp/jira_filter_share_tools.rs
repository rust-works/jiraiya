//! MCP tool handlers for the share permissions of saved JIRA filters.
//!
//! As in [`super::jira_filter_tools`], each tool is a thin handler that
//! builds a client with `create_client` and delegates to a `*_yaml` helper,
//! which takes the client directly so tests can point it at a `wiremock`
//! server.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock as Content},
    schemars, tool, tool_router, ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::error::tool_error;
use super::server::JiraiyaServer;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_filter_share::{FilterSharePermission, FilterShareSpec, ShareScope};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_filter_share_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterShareListParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
}

/// Parameters for the `jira_filter_share_add` tool. Name exactly one of
/// `project`, `group`, `group_id`, `account_id`, `authenticated` or `global`.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct FilterShareAddParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// Shares with this project (key or ID), or with one role in it when
    /// `role` is set.
    #[serde(default)]
    pub project: Option<String>,
    /// Shares with this role (name or ID) of `project` instead of the whole
    /// project. Needs `project`.
    #[serde(default)]
    pub role: Option<String>,
    /// Shares with this group, by name.
    #[serde(default)]
    pub group: Option<String>,
    /// Shares with this group, by ID.
    #[serde(default)]
    pub group_id: Option<String>,
    /// Shares with this user (account ID, from `jira_user_search`).
    #[serde(default)]
    pub account_id: Option<String>,
    /// `true` shares with every logged-in user.
    #[serde(default)]
    pub authenticated: bool,
    /// `true` shares with everyone, including anonymous users (most sites
    /// refuse it).
    #[serde(default)]
    pub global: bool,
}

/// Parameters for the `jira_filter_share_remove` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterShareRemoveParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// Share permission ID (from `jira_filter_share_list`). Jira renumbers a
    /// filter's share permissions whenever they change.
    pub permission_id: String,
    /// Must be `true` to authorise the removal; the tool refuses (without
    /// calling the API) when `false`.
    #[serde(default)]
    pub confirm: bool,
}

/// Parameters for the `jira_filter_share_default` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterShareDefaultParams {
    /// Sets your default share scope for new filters and dashboards to
    /// `global`, `authenticated` or `private`. Omit to read it.
    #[serde(default)]
    pub scope: Option<ShareScope>,
}

/// The one share target `params` names, or an error when it names none, more
/// than one, or a `role` without a `project`.
fn share_spec(params: &FilterShareAddParams) -> Result<FilterShareSpec> {
    if params.role.is_some() && params.project.is_none() {
        return Err(anyhow!(
            "`role` needs `project`: name the project the role belongs to."
        ));
    }
    let mut specs = Vec::new();
    if let Some(project) = &params.project {
        specs.push(FilterShareSpec::Project {
            project: project.clone(),
            role: params.role.clone(),
        });
    }
    if let Some(group) = &params.group {
        specs.push(FilterShareSpec::Group(group.clone()));
    }
    if let Some(group_id) = &params.group_id {
        specs.push(FilterShareSpec::GroupId(group_id.clone()));
    }
    if let Some(account_id) = &params.account_id {
        specs.push(FilterShareSpec::User(account_id.clone()));
    }
    if params.authenticated {
        specs.push(FilterShareSpec::Authenticated);
    }
    if params.global {
        specs.push(FilterShareSpec::Global);
    }
    match (specs.pop(), specs.is_empty()) {
        (Some(spec), true) => Ok(spec),
        _ => Err(anyhow!(
            "Name exactly one of `project`, `group`, `group_id`, `account_id`, \
             `authenticated: true` or `global: true` to share with."
        )),
    }
}

pub(crate) async fn filter_share_list_yaml(
    client: &AtlassianClient,
    filter_id: &str,
) -> Result<String> {
    let shares = client.get_filter_share_permissions(filter_id).await?;
    serde_norway::to_string(&shares).context("Failed to serialize share permissions as YAML")
}

pub(crate) async fn filter_share_add_yaml(
    client: &AtlassianClient,
    params: &FilterShareAddParams,
) -> Result<String> {
    let spec = share_spec(params)?;
    let shares = client
        .add_filter_share_permission(&params.filter_id, &spec)
        .await?;
    serde_norway::to_string(&shares).context("Failed to serialize share permissions as YAML")
}

/// Refuses an unconfirmed removal. The handler checks this before reading
/// credentials, so the refusal is what a caller sees either way.
fn ensure_remove_confirmed(filter_id: &str, permission_id: &str, confirm: bool) -> Result<()> {
    if confirm {
        return Ok(());
    }
    Err(anyhow!(
        "Refusing to remove share permission {permission_id} from filter {filter_id}: pass \
         `confirm: true` to authorise it."
    ))
}

/// What `jira_filter_share_remove` returns.
#[derive(Serialize)]
struct ShareRemoved {
    status: &'static str,
    shared_with: String,
    removed: FilterSharePermission,
}

/// Removes the share permission after checking the filter still has it:
/// Jira answers a delete of an ID the filter does not have with success.
pub(crate) async fn filter_share_remove_yaml(
    client: &AtlassianClient,
    params: &FilterShareRemoveParams,
) -> Result<String> {
    ensure_remove_confirmed(&params.filter_id, &params.permission_id, params.confirm)?;
    let permission = client
        .find_filter_share_permission(&params.filter_id, &params.permission_id)
        .await?;
    client
        .delete_filter_share_permission(&params.filter_id, &params.permission_id)
        .await?;
    serde_norway::to_string(&ShareRemoved {
        status: "ok",
        shared_with: permission.describe(),
        removed: permission,
    })
    .context("Failed to serialize status as YAML")
}

pub(crate) async fn filter_share_default_yaml(
    client: &AtlassianClient,
    scope: Option<ShareScope>,
) -> Result<String> {
    let scope = match scope {
        Some(scope) => client.set_default_share_scope(scope).await?,
        None => client.get_default_share_scope().await?,
    };
    serde_norway::to_string(&scope).context("Failed to serialize share scope as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_filter_share_tool_router` fn.
#[tool_router(router = jira_filter_share_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list a filter's share permissions.
    #[tool(
        description = "List who a saved JIRA filter (by `filter_id`) is shared with: each share \
                       permission's `id`, `type` and its project, role, group or user. An empty \
                       list means only the owner can see it. Jira renumbers the IDs whenever \
                       the shares change. Returns YAML. Mirrors \
                       `jiraiya jira filter share list`.",
        annotations(
            title = "List Jira filter shares",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_list(
        &self,
        Parameters(params): Parameters<FilterShareListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_share_list_yaml(&client, &params.filter_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(CallToolResult::success(vec![Content::text(yaml)]))
    }

    /// Tool: share a filter.
    #[tool(
        description = "Share a saved JIRA filter (by `filter_id`) with exactly one of: \
                       `project` (key or ID; add `role`, a name or ID, for one project role), \
                       `group` (name), `group_id`, `account_id` (a user, from \
                       `jira_user_search`), `authenticated: true` (every logged-in user) or \
                       `global: true` (everyone; most sites refuse it). Only the owner can. \
                       Returns YAML for all of the filter's share permissions, renumbered. \
                       Mirrors `jiraiya jira filter share add`.",
        annotations(
            title = "Share Jira filter",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_add(
        &self,
        Parameters(params): Parameters<FilterShareAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_share_add_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(CallToolResult::success(vec![Content::text(yaml)]))
    }

    /// Tool: remove one of a filter's share permissions.
    #[tool(
        description = "Remove one share permission (`permission_id`, from \
                       `jira_filter_share_list`) from a saved JIRA filter (`filter_id`). Only \
                       the owner can. Pass `confirm: true` to authorise — without it the tool \
                       refuses and makes no API call. Fails, removing nothing, when the filter \
                       has no such permission (IDs change whenever its shares change). Returns \
                       YAML `{status: ok, shared_with, removed}`. Mirrors \
                       `jiraiya jira filter share remove`.",
        annotations(
            title = "Remove Jira filter share",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_remove(
        &self,
        Parameters(params): Parameters<FilterShareRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            ensure_remove_confirmed(&params.filter_id, &params.permission_id, params.confirm)?;
            let (client, _) = create_client()?;
            filter_share_remove_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(CallToolResult::success(vec![Content::text(yaml)]))
    }

    /// Tool: read or set the default share scope.
    #[tool(
        description = "Read your default share scope for new saved JIRA filters and dashboards \
                       (`GLOBAL`, `AUTHENTICATED` or `PRIVATE`), or set it with `scope`: \
                       `global`, `authenticated` or `private`. Returns YAML `{scope}`. Mirrors \
                       `jiraiya jira filter share default`.",
        annotations(
            title = "Show or set default filter share scope",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_default(
        &self,
        Parameters(params): Parameters<FilterShareDefaultParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_share_default_yaml(&client, params.scope).await
        })
        .await
        .map_err(tool_error)?;
        Ok(CallToolResult::success(vec![Content::text(yaml)]))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_filter_share::tests::{project_share_json, role_share_json};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn add_params(json: serde_json::Value) -> FilterShareAddParams {
        serde_json::from_value(json).unwrap()
    }

    fn remove_params(permission_id: &str, confirm: bool) -> FilterShareRemoveParams {
        FilterShareRemoveParams {
            filter_id: "10000".to_string(),
            permission_id: permission_id.to_string(),
            confirm,
        }
    }

    /// Points credentials at `server`; bind both values for the call.
    fn handler_env(
        server: &MockServer,
    ) -> (
        crate::atlassian::auth::test_util::EnvGuard,
        tempfile::TempDir,
    ) {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (guard, home)
    }

    async fn mount_list(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_share_json(7),
                role_share_json(20002)
            ])))
            .mount(server)
            .await;
    }

    #[test]
    fn share_spec_maps_each_target() {
        let cases = [
            (
                serde_json::json!({"filter_id": "1", "project": "PROJ"}),
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
            ),
            (
                serde_json::json!({"filter_id": "1", "project": "PROJ", "role": "Developers"}),
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
            ),
            (
                serde_json::json!({"filter_id": "1", "group": "devs"}),
                FilterShareSpec::Group("devs".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "group_id": "g-1"}),
                FilterShareSpec::GroupId("g-1".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "account_id": "acc-1"}),
                FilterShareSpec::User("acc-1".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "authenticated": true}),
                FilterShareSpec::Authenticated,
            ),
            (
                serde_json::json!({"filter_id": "1", "global": true}),
                FilterShareSpec::Global,
            ),
        ];
        for (json, spec) in cases {
            assert_eq!(
                share_spec(&add_params(json.clone())).unwrap(),
                spec,
                "{json}"
            );
        }
    }

    #[test]
    fn share_spec_needs_exactly_one_target() {
        for json in [
            serde_json::json!({"filter_id": "1"}),
            serde_json::json!({"filter_id": "1", "project": "PROJ", "group": "devs"}),
            serde_json::json!({"filter_id": "1", "authenticated": true, "global": true}),
        ] {
            let err = share_spec(&add_params(json)).unwrap_err();
            assert!(err.to_string().starts_with("Name exactly one of"), "{err}");
        }
        let err = share_spec(&add_params(
            serde_json::json!({"filter_id": "1", "role": "Developers", "group": "devs"}),
        ))
        .unwrap_err();
        assert!(
            err.to_string().starts_with("`role` needs `project`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filter_share_list_yaml_lists_the_permissions() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        let yaml = filter_share_list_yaml(&mock_client(&server), "10000")
            .await
            .unwrap();
        assert!(
            yaml.starts_with("filter_id: '10000'\npermissions:\n"),
            "{yaml}"
        );
        assert!(yaml.contains("role_name: Developers"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_add_yaml_posts_the_share() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(
                serde_json::json!({"type": "user", "accountId": "acc-1"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!([
                {"id": 3, "type": "user", "user": {"accountId": "acc-1", "displayName": "Alice"}}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_share_add_yaml(
            &mock_client(&server),
            &add_params(serde_json::json!({"filter_id": "10000", "account_id": "acc-1"})),
        )
        .await
        .unwrap();
        assert!(yaml.contains("user_display_name: Alice"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_add_yaml_rejects_no_target_without_a_request() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err =
            filter_share_add_yaml(&client, &add_params(serde_json::json!({"filter_id": "1"})))
                .await
                .unwrap_err();
        assert!(err.to_string().starts_with("Name exactly one of"), "{err}");
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_refuses_without_confirm() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err = filter_share_remove_yaml(&client, &remove_params("20002", false))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to remove share permission 20002 from filter 10000: pass `confirm: true` \
             to authorise it."
        );
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_checks_then_deletes() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/20002"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_share_remove_yaml(&mock_client(&server), &remove_params("20002", true))
            .await
            .unwrap();
        assert!(
            yaml.starts_with("status: ok\nshared_with: project PROJ, role Developers\nremoved:\n"),
            "{yaml}"
        );
        assert!(
            yaml.contains("shared_with: project PROJ, role Developers"),
            "{yaml}"
        );
        assert!(yaml.contains("id: '20002'"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_refuses_a_stale_id_without_a_delete() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let err = filter_share_remove_yaml(&mock_client(&server), &remove_params("20001", true))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no share permission 20001."),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_propagates_a_delete_error() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/7"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not the owner"))
            .mount(&server)
            .await;
        let err = filter_share_remove_yaml(&mock_client(&server), &remove_params("7", true))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn filter_share_default_yaml_reads_and_sets() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .and(body_json(serde_json::json!({"scope": "GLOBAL"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "GLOBAL"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server);
        assert_eq!(
            filter_share_default_yaml(&client, None).await.unwrap(),
            "scope: PRIVATE\n"
        );
        assert_eq!(
            filter_share_default_yaml(&client, Some(ShareScope::Global))
                .await
                .unwrap(),
            "scope: GLOBAL\n"
        );
    }

    #[test]
    fn default_params_take_a_lowercase_scope() {
        let params: FilterShareDefaultParams =
            serde_json::from_value(serde_json::json!({"scope": "authenticated"})).unwrap();
        assert_eq!(params.scope, Some(ShareScope::Authenticated));
        let params: FilterShareDefaultParams =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(params.scope, None);
    }

    #[test]
    fn router_registers_every_share_tool() {
        let router = JiraiyaServer::jira_filter_share_tool_router();
        for name in [
            "jira_filter_share_list",
            "jira_filter_share_add",
            "jira_filter_share_remove",
            "jira_filter_share_default",
        ] {
            assert!(router.has_route(name), "missing route: {name}");
        }
    }

    // ── handlers, end to end through create_client ─────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn handlers_reach_the_api() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(serde_json::json!({"type": "authenticated"})))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!([{"id": 9, "type": "loggedin"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let s = JiraiyaServer::new();
        let results = [
            s.jira_filter_share_list(Parameters(FilterShareListParams {
                filter_id: "10000".to_string(),
            }))
            .await,
            s.jira_filter_share_add(Parameters(FilterShareAddParams {
                filter_id: "10000".to_string(),
                authenticated: true,
                ..FilterShareAddParams::default()
            }))
            .await,
            s.jira_filter_share_remove(Parameters(remove_params("7", true)))
                .await,
            s.jira_filter_share_default(Parameters(FilterShareDefaultParams { scope: None }))
                .await,
        ];
        for r in results {
            assert!(!r.unwrap().is_error.unwrap_or(false));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unconfirmed_remove_is_refused_before_reading_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let err = JiraiyaServer::new()
            .jira_filter_share_remove(Parameters(remove_params("7", false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("pass `confirm: true`"), "{err:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handler_errors_become_tool_errors() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let s = JiraiyaServer::new();
        assert!(s
            .jira_filter_share_list(Parameters(FilterShareListParams {
                filter_id: "10000".to_string(),
            }))
            .await
            .is_err());
        assert!(s
            .jira_filter_share_add(Parameters(FilterShareAddParams {
                filter_id: "10000".to_string(),
                global: true,
                ..FilterShareAddParams::default()
            }))
            .await
            .is_err());
        assert!(s
            .jira_filter_share_default(Parameters(FilterShareDefaultParams {
                scope: Some(ShareScope::Private),
            }))
            .await
            .is_err());
    }
}
