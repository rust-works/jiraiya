//! MCP tool handlers for saved JIRA filters.
//!
//! As in [`super::jira_tools`], each tool is a thin handler that builds a
//! client with `create_client` and delegates to a `*_yaml` helper, which
//! takes the client directly so tests can point it at a `wiremock` server.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::dry_run::{dry_run_checked_yaml, dry_run_delete_yaml};
use super::error::tool_error;
use super::jira_filter_share_tools::{share_specs, FilterShareTarget, TargetList};
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, confirmation_result};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_filter::{FilterListScope, FilterUpdate, NewFilter};
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` of `jira_filter_list`, matching `jira filter list`.
const fn default_limit_50() -> u32 {
    50
}

/// Default `favourite` of `jira_filter_favourite`: add.
const fn default_true() -> bool {
    true
}

/// Parameters for the `jira_filter_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterListParams {
    /// Lists only the filters you own. Cannot be combined with the other
    /// selectors.
    #[serde(default)]
    pub mine: bool,
    /// Lists only your favourite filters. Cannot be combined with the other
    /// selectors.
    #[serde(default)]
    pub favourite: bool,
    /// Lists filters whose name contains this text.
    #[serde(default)]
    pub name: Option<String>,
    /// Lists filters owned by this account ID (from `jira_user_search`).
    #[serde(default)]
    pub owner_account_id: Option<String>,
    /// Maximum number of filters to return. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_filter_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterGetParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
}

/// Parameters for the `jira_filter_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterCreateParams {
    /// Filter name; it must be unique among your filters.
    pub name: String,
    /// The filter's JQL query.
    pub jql: String,
    /// Filter description.
    #[serde(default)]
    pub description: Option<String>,
    /// Also adds the filter to your favourites. Defaults to false.
    #[serde(default)]
    pub favourite: bool,
    /// Who to share the new filter with. Omit (or `[]`) for your default
    /// share scope.
    #[serde(default)]
    pub share: Vec<FilterShareTarget>,
    /// Who besides you can edit the new filter (projects, roles, groups or
    /// users).
    #[serde(default)]
    pub editors: Vec<FilterShareTarget>,
    /// When true, check what Jira would refuse without writing, and return the
    /// would-be request (`outcome`, method, path, body, and `not_checked`
    /// where something could not be checked) without creating the filter.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_filter_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterUpdateParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// New name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New JQL. Omit to leave unchanged.
    #[serde(default)]
    pub jql: Option<String>,
    /// New description; an empty string clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Who to share the filter with, replacing every current share; `[]`
    /// removes them all. Omit to leave unchanged.
    #[serde(default)]
    pub share: Option<Vec<FilterShareTarget>>,
    /// Who besides the owner can edit the filter (projects, roles, groups or
    /// users), replacing every current editor; `[]` removes them all. Omit to
    /// leave unchanged.
    #[serde(default)]
    pub editors: Option<Vec<FilterShareTarget>>,
}

/// Parameters for the `jira_filter_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterDeleteParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the filter and return the would-be request (`outcome`
    /// naming it, method, path) without deleting it (and without requiring
    /// `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_filter_favourite` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterFavouriteParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// `true` (the default) adds the filter to your favourites; `false`
    /// removes it.
    #[serde(default = "default_true")]
    pub favourite: bool,
}

/// The listing `params` asks for, or an error when it names more than one.
fn filter_list_scope(params: &FilterListParams) -> Result<FilterListScope> {
    let narrowed = params.name.is_some() || params.owner_account_id.is_some();
    match (params.mine, params.favourite, narrowed) {
        (true, false, false) => Ok(FilterListScope::Mine),
        (false, true, false) => Ok(FilterListScope::Favourite),
        (false, false, _) => Ok(FilterListScope::Search {
            name: params.name.clone(),
            owner_account_id: params.owner_account_id.clone(),
        }),
        _ => Err(anyhow!(
            "Choose one of `mine`, `favourite`, or `name`/`owner_account_id`."
        )),
    }
}

pub(crate) async fn filter_list_yaml(
    client: &AtlassianClient,
    params: &FilterListParams,
) -> Result<String> {
    let scope = filter_list_scope(params)?;
    let filters = client.get_filters(&scope, params.limit).await?;
    serde_norway::to_string(&filters).context("Failed to serialize filters as YAML")
}

pub(crate) async fn filter_get_yaml(client: &AtlassianClient, filter_id: &str) -> Result<String> {
    let filter = client.get_filter(filter_id).await?;
    serde_norway::to_string(&filter).context("Failed to serialize filter as YAML")
}

pub(crate) async fn filter_create_yaml(
    client: &AtlassianClient,
    params: &FilterCreateParams,
) -> Result<String> {
    let shares = share_specs(TargetList::Share, Some(&params.share))?.unwrap_or_default();
    let editors = share_specs(TargetList::Editors, Some(&params.editors))?.unwrap_or_default();
    if params.dry_run {
        let plan = client
            .plan_filter_create(&NewFilter {
                name: &params.name,
                jql: &params.jql,
                description: params.description.as_deref(),
                favourite: params.favourite,
                shares: &shares,
                editors: &editors,
            })
            .await?;
        return dry_run_checked_yaml(
            format!("Filter {:?} would be created.", params.name),
            plan.request.method,
            client.path_of(&plan.request.url),
            plan.request.body,
            plan.warnings,
            plan.not_checked,
        );
    }
    let filter = client
        .create_filter(
            &params.name,
            &params.jql,
            params.description.as_deref(),
            params.favourite,
            &shares,
            &editors,
        )
        .await?;
    serde_norway::to_string(&filter).context("Failed to serialize filter as YAML")
}

pub(crate) async fn filter_update_yaml(
    client: &AtlassianClient,
    params: FilterUpdateParams,
) -> Result<String> {
    let update = FilterUpdate {
        share_permissions: share_specs(TargetList::Share, params.share.as_deref())?,
        edit_permissions: share_specs(TargetList::Editors, params.editors.as_deref())?,
        name: params.name,
        jql: params.jql,
        description: params.description,
    };
    if update.is_empty() {
        return Err(anyhow!(
            "Nothing to update: supply at least one of `name`, `jql`, `description`, `share` or \
             `editors`."
        ));
    }
    let filter = client.update_filter(&params.filter_id, &update).await?;
    serde_norway::to_string(&filter).context("Failed to serialize filter as YAML")
}

/// Refuses an unconfirmed delete. The handler checks this before reading
/// credentials, so the refusal is what a caller sees either way.
fn ensure_delete_confirmed(filter_id: &str, confirm: bool) -> Result<()> {
    if confirm {
        return Ok(());
    }
    Err(anyhow!(
        "Refusing to delete filter {filter_id}: pass `confirm: true` to authorise this irreversible operation."
    ))
}

pub(crate) async fn filter_delete_yaml(
    client: &AtlassianClient,
    filter_id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.filter_url(filter_id)?;
        let target = client.filter_delete_target(filter_id).await?;
        return dry_run_delete_yaml(&target.name, client.path_of(&url));
    }
    ensure_delete_confirmed(filter_id, confirm)?;
    client.delete_filter(filter_id).await?;
    serde_norway::to_string(&serde_json::json!({"status": "ok"}))
        .context("Failed to serialize status as YAML")
}

pub(crate) async fn filter_favourite_yaml(
    client: &AtlassianClient,
    filter_id: &str,
    favourite: bool,
) -> Result<String> {
    let filter = client.set_filter_favourite(filter_id, favourite).await?;
    serde_norway::to_string(&filter).context("Failed to serialize filter as YAML")
}

/// The answer of a write that returns the filter, `yaml`: the cap never cuts
/// its first line, the filter's `id`, which for a new filter the caller has
/// nowhere else.
fn filter_change_result(yaml: String) -> CallToolResult {
    let id = yaml.find('\n').map_or(yaml.len(), |end| end + 1);
    build_record_result(yaml, 0..id)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_filter_tool_router` fn.
#[tool_router(router = jira_filter_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list saved filters.
    #[tool(
        description = "List saved JIRA filters with their JQL. By default every filter visible \
                       to you, narrowed by `name` (text the name contains) and/or \
                       `owner_account_id`; or `mine: true` for the filters you own, or \
                       `favourite: true` for your favourites (one of the three). `limit` \
                       defaults to 50; `0` means unlimited. Returns YAML. Run one with \
                       `jira_search` `filter_id`. Mirrors `jiraiya jira filter list`.",
        annotations(
            title = "List Jira filters",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_list(
        &self,
        Parameters(params): Parameters<FilterListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: get one saved filter.
    #[tool(
        description = "Get one saved JIRA filter by `filter_id`: name, description, JQL, owner, \
                       whether it is a favourite, its URL, who it is shared with and who else \
                       can edit it. Returns YAML. Mirrors \
                       `jiraiya jira filter show`.",
        annotations(
            title = "Get Jira filter",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_get(
        &self,
        Parameters(params): Parameters<FilterGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_get_yaml(&client, &params.filter_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a saved filter.
    #[tool(
        description = "Create a saved JIRA filter from `name` (unique among your filters) and \
                       `jql`, with optional `description` and `favourite: true`. `share` lists \
                       who to share it with and `editors` who else can edit it, each entry \
                       shaped like `jira_filter_share_add`'s target (`project` with an optional \
                       `role`, `group`, `group_id`, `account_id`, and for `share` also \
                       `authenticated` or `global`). Without `share` it gets your default \
                       share scope. Returns YAML for the new filter. Set `dry_run: true` to \
                       check, without writing, what Jira would refuse (the name, the JQL and \
                       who may be shared with) and preview the request; `not_checked` lists \
                       what could not be checked. Defaults to false. Mirrors \
                       `jiraiya jira filter create` (and `--dry-run`).",
        annotations(
            title = "Create Jira filter",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_create(
        &self,
        Parameters(params): Parameters<FilterCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_create_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(if params.dry_run {
            build_truncated_result(yaml)
        } else {
            filter_change_result(yaml)
        })
    }

    /// Tool: update a saved filter.
    #[tool(
        description = "Change a saved JIRA filter's `name`, `jql`, `description`, `share` and/or \
                       `editors` (by `filter_id`; supply at least one; the others are kept). \
                       `share` and `editors` take targets as `jira_filter_create` does and \
                       replace the filter's current shares or editors; `[]` removes them all. \
                       Only the owner can. Returns YAML for the updated filter. Mirrors \
                       `jiraiya jira filter update`.",
        annotations(
            title = "Update Jira filter",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_update(
        &self,
        Parameters(params): Parameters<FilterUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_update_yaml(&client, params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(filter_change_result(yaml))
    }

    /// Tool: delete a saved filter.
    #[tool(
        description = "Delete a saved JIRA filter (by `filter_id`). Only the owner or a Jira \
                       administrator can. Irreversible: pass `confirm: true` to authorise — \
                       without it the tool refuses and makes no API call. Returns YAML \
                       `{status: ok}`. Set `dry_run: true` (no `confirm` needed) to read the \
                       filter and preview the request (`outcome` naming it, method, path) \
                       without deleting it; one that does not exist fails the dry run. Mirrors \
                       `jiraiya jira filter delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira filter",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_delete(
        &self,
        Parameters(params): Parameters<FilterDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            if !params.dry_run {
                ensure_delete_confirmed(&params.filter_id, params.confirm)?;
            }
            let (client, _) = create_client()?;
            filter_delete_yaml(&client, &params.filter_id, params.confirm, params.dry_run).await
        })
        .await
        .map_err(tool_error)?;
        Ok(if params.dry_run {
            build_truncated_result(yaml)
        } else {
            confirmation_result(yaml)
        })
    }

    /// Tool: add or remove a favourite filter.
    #[tool(
        description = "Add a saved JIRA filter (by `filter_id`) to your favourites, or remove \
                       it with `favourite: false`. Returns YAML for the filter. Mirrors \
                       `jiraiya jira filter favourite` / `unfavourite`.",
        annotations(
            title = "Favourite or unfavourite Jira filter",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_favourite(
        &self,
        Parameters(params): Parameters<FilterFavouriteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_favourite_yaml(&client, &params.filter_id, params.favourite).await
        })
        .await
        .map_err(tool_error)?;
        Ok(filter_change_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn filter_json(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": name,
            "jql": "type = Bug",
            "owner": {"displayName": "Alice", "accountId": "acc-1"},
            "favourite": true
        })
    }

    fn list_params(json: serde_json::Value) -> FilterListParams {
        serde_json::from_value(json).unwrap()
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

    #[test]
    fn list_params_default_to_a_search_of_fifty() {
        let params = list_params(serde_json::json!({}));
        assert_eq!(params.limit, 50);
        assert_eq!(
            filter_list_scope(&params).unwrap(),
            FilterListScope::Search {
                name: None,
                owner_account_id: None
            }
        );
    }

    #[test]
    fn list_scope_follows_the_selector() {
        assert_eq!(
            filter_list_scope(&list_params(serde_json::json!({"mine": true}))).unwrap(),
            FilterListScope::Mine
        );
        assert_eq!(
            filter_list_scope(&list_params(serde_json::json!({"favourite": true}))).unwrap(),
            FilterListScope::Favourite
        );
        assert_eq!(
            filter_list_scope(&list_params(
                serde_json::json!({"name": "bugs", "owner_account_id": "acc-1"})
            ))
            .unwrap(),
            FilterListScope::Search {
                name: Some("bugs".to_string()),
                owner_account_id: Some("acc-1".to_string())
            }
        );
    }

    #[test]
    fn list_scope_rejects_two_selectors() {
        for json in [
            serde_json::json!({"mine": true, "favourite": true}),
            serde_json::json!({"mine": true, "name": "x"}),
            serde_json::json!({"favourite": true, "owner_account_id": "a"}),
        ] {
            let err = filter_list_scope(&list_params(json)).unwrap_err();
            assert!(err.to_string().contains("Choose one of"), "{err}");
        }
    }

    #[tokio::test]
    async fn filter_list_yaml_searches_by_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("filterName", "bugs"))
            .and(query_param("maxResults", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("10000", "Bugs")],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_list_yaml(
            &mock_client(&server),
            &list_params(serde_json::json!({"name": "bugs", "limit": 10})),
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: Bugs"), "{yaml}");
        assert!(yaml.contains("jql: type = Bug"), "{yaml}");
        assert!(yaml.contains("total: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_list_yaml_rejects_two_selectors_without_a_request() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err = filter_list_yaml(
            &client,
            &list_params(serde_json::json!({"mine": true, "favourite": true})),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Choose one of"));
    }

    #[tokio::test]
    async fn filter_get_yaml_returns_the_filter() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_get_yaml(&mock_client(&server), "10000")
            .await
            .unwrap();
        assert!(yaml.contains("id: '10000'"), "{yaml}");
        assert!(yaml.contains("owner: Alice"), "{yaml}");
        assert!(yaml.contains("owner_account_id: acc-1"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_create_yaml_posts_the_filter() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(
                serde_json::json!({"name": "Bugs", "jql": "type = Bug"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let params: FilterCreateParams =
            serde_json::from_value(serde_json::json!({"name": "Bugs", "jql": "type = Bug"}))
                .unwrap();
        let yaml = filter_create_yaml(&mock_client(&server), &params)
            .await
            .unwrap();
        assert!(yaml.contains("id: '10000'"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_update_yaml_puts_only_the_given_fields() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({"jql": "type = Story"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let params: FilterUpdateParams = serde_json::from_value(
            serde_json::json!({"filter_id": "10000", "jql": "type = Story"}),
        )
        .unwrap();
        filter_update_yaml(&mock_client(&server), params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn filter_create_yaml_sends_share_and_editors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(serde_json::json!({
                "name": "Bugs",
                "jql": "type = Bug",
                "sharePermissions": [{"type": "authenticated"}],
                "editPermissions": [{"type": "group", "group": {"groupId": "g-1"}}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let params: FilterCreateParams = serde_json::from_value(serde_json::json!({
            "name": "Bugs",
            "jql": "type = Bug",
            "share": [{"authenticated": true}],
            "editors": [{"group_id": "g-1"}]
        }))
        .unwrap();
        filter_create_yaml(&mock_client(&server), &params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn filter_create_yaml_refuses_a_bad_target_without_a_request() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        for (json, message) in [
            (
                serde_json::json!({"share": [{"group": "devs"}, {}]}),
                "`share[1]`: Name exactly one of",
            ),
            (
                serde_json::json!({"editors": [{"global": true}]}),
                "`editors[0]`: Edit permissions go to",
            ),
        ] {
            let mut json = json;
            json["name"] = "Bugs".into();
            json["jql"] = "type = Bug".into();
            let params: FilterCreateParams = serde_json::from_value(json).unwrap();
            let err = filter_create_yaml(&client, &params).await.unwrap_err();
            assert!(err.to_string().starts_with(message), "{err}");
        }
    }

    #[tokio::test]
    async fn filter_update_yaml_replaces_and_clears_lists() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({
                "sharePermissions": [],
                "editPermissions": [{"type": "user", "user": {"accountId": "0000000000000000000acc02"}}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let params: FilterUpdateParams = serde_json::from_value(serde_json::json!({
            "filter_id": "10000",
            "share": [],
            "editors": [{"account_id": "0000000000000000000acc02"}]
        }))
        .unwrap();
        filter_update_yaml(&mock_client(&server), params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn filter_update_yaml_without_fields_errors() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let params: FilterUpdateParams =
            serde_json::from_value(serde_json::json!({"filter_id": "10000"})).unwrap();
        let err = filter_update_yaml(&client, params).await.unwrap_err();
        assert!(err.to_string().contains("Nothing to update"));
    }

    #[tokio::test]
    async fn filter_delete_yaml_refuses_without_confirm() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err = filter_delete_yaml(&client, "10000", false, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to delete filter 10000: pass `confirm: true` to authorise this irreversible operation."
        );
    }

    #[tokio::test]
    async fn filter_delete_yaml_dry_run_names_the_filter_and_deletes_nothing() {
        let server = MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/filter/10000",
            filter_json("10000", "My bugs"),
        )
        .await;
        let client = mock_client(&server);

        let yaml = filter_delete_yaml(&client, "10000", false, true)
            .await
            .unwrap();

        assert!(
            yaml.contains("outcome: Filter 10000 (My bugs) would be deleted."),
            "{yaml}"
        );
        assert!(yaml.contains("method: DELETE"), "{yaml}");
        assert!(yaml.contains("path: /rest/api/3/filter/10000"), "{yaml}");
        let err = filter_delete_yaml(&client, "404", false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Filter 404 does not exist"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn filter_delete_yaml_deletes_with_confirm() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_delete_yaml(&mock_client(&server), "10000", true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\n");
    }

    #[tokio::test]
    async fn filter_favourite_yaml_adds_and_removes() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server);
        filter_favourite_yaml(&client, "10000", true).await.unwrap();
        filter_favourite_yaml(&client, "10000", false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn filter_favourite_yaml_uses_the_1_0_endpoint_on_server_dc() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/1.0/filters/10000/favourite"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_favourite_yaml(
            &crate::test_support::pat_client(&server.uri()),
            "10000",
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("name: Bugs"), "{yaml}");
        assert!(yaml.contains("favourite: true"), "{yaml}");
    }

    #[test]
    fn favourite_params_default_to_adding() {
        let params: FilterFavouriteParams =
            serde_json::from_value(serde_json::json!({"filter_id": "1"})).unwrap();
        assert!(params.favourite);
    }

    #[test]
    fn router_registers_every_filter_tool() {
        let router = JiraiyaServer::jira_filter_tool_router();
        for name in [
            "jira_filter_list",
            "jira_filter_get",
            "jira_filter_create",
            "jira_filter_update",
            "jira_filter_delete",
            "jira_filter_favourite",
        ] {
            assert!(router.has_route(name), "missing route: {name}");
        }
    }

    // ── handlers, end to end through create_client ─────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn handlers_reach_the_api() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([filter_json("10000", "Bugs")])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let s = JiraiyaServer::new();
        let results = [
            s.jira_filter_list(Parameters(list_params(serde_json::json!({"mine": true}))))
                .await,
            s.jira_filter_get(Parameters(FilterGetParams {
                filter_id: "10000".to_string(),
            }))
            .await,
            s.jira_filter_create(Parameters(FilterCreateParams {
                name: "Bugs".to_string(),
                jql: "type = Bug".to_string(),
                description: None,
                favourite: false,
                share: vec![],
                editors: vec![],
                dry_run: false,
            }))
            .await,
            s.jira_filter_update(Parameters(FilterUpdateParams {
                filter_id: "10000".to_string(),
                name: Some("Renamed".to_string()),
                jql: None,
                description: None,
                share: None,
                editors: None,
            }))
            .await,
            s.jira_filter_delete(Parameters(FilterDeleteParams {
                dry_run: false,
                filter_id: "10000".to_string(),
                confirm: true,
            }))
            .await,
            s.jira_filter_favourite(Parameters(FilterFavouriteParams {
                filter_id: "10000".to_string(),
                favourite: true,
            }))
            .await,
        ];
        for r in results {
            assert!(!r.unwrap().is_error.unwrap_or(false));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_handler_previews_without_confirm() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);

        let result = JiraiyaServer::new()
            .jira_filter_delete(Parameters(FilterDeleteParams {
                dry_run: true,
                filter_id: "10000".to_string(),
                confirm: false,
            }))
            .await
            .unwrap();

        assert!(!result.is_error.unwrap_or(false));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unconfirmed_delete_is_refused_before_reading_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let err = JiraiyaServer::new()
            .jira_filter_delete(Parameters(FilterDeleteParams {
                dry_run: false,
                filter_id: "10000".to_string(),
                confirm: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("pass `confirm: true`"), "{err:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handler_errors_become_tool_errors() {
        let server = MockServer::start().await;
        let (_g, _home) = handler_env(&server);
        let s = JiraiyaServer::new();
        assert!(s
            .jira_filter_delete(Parameters(FilterDeleteParams {
                dry_run: false,
                filter_id: "10000".to_string(),
                confirm: false,
            }))
            .await
            .is_err());
    }

    // ── max_response_bytes (rust-works/jiraiya#568) ──

    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

    #[tokio::test]
    async fn filter_answers_are_capped_but_keep_what_a_write_did() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("10000", "Bugs")], "isLast": true, "total": 1
            })))
            .mount(&server)
            .await;
        for (verb, route) in [
            ("POST", "/rest/api/3/filter"),
            ("PUT", "/rest/api/3/filter/10000"),
            ("PUT", "/rest/api/3/filter/10000/favourite"),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")),
                )
                .mount(&server)
                .await;
        }
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (_guard, _home) = handler_env(&server);
        let _cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();
        let id = || "10000".to_string();

        let listed = tools
            .jira_filter_list(Parameters(list_params(serde_json::json!({}))))
            .await
            .unwrap();
        assert!(cut_answer(&listed).ends_with("[output truncated]"));
        let got = tools
            .jira_filter_get(Parameters(FilterGetParams { filter_id: id() }))
            .await
            .unwrap();
        assert_eq!(cut_answer(&got), "i\n\n[output truncated]");

        let kept = "id: '10000'\n\n\n[output truncated]";
        let created = tools
            .jira_filter_create(Parameters(
                serde_json::from_value(serde_json::json!({"name": "Bugs", "jql": "type = Bug"}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(cut_answer(&created), kept);
        let updated = tools
            .jira_filter_update(Parameters(
                serde_json::from_value(serde_json::json!({"filter_id": "10000", "name": "Bugs"}))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(cut_answer(&updated), kept);
        let favourited = tools
            .jira_filter_favourite(Parameters(FilterFavouriteParams {
                filter_id: id(),
                favourite: true,
            }))
            .await
            .unwrap();
        assert_eq!(cut_answer(&favourited), kept);

        let deleted = tools
            .jira_filter_delete(Parameters(FilterDeleteParams {
                dry_run: false,
                filter_id: id(),
                confirm: true,
            }))
            .await
            .unwrap();
        assert_eq!(texts(&deleted), ["status: ok\n"]);
    }

    #[tokio::test]
    async fn filter_create_dry_run_previews_the_request_without_posting() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let params: FilterCreateParams =
            serde_json::from_value(serde_json::json!({"name": "Bugs", "jql": "", "dry_run": true}))
                .unwrap();
        let yaml = filter_create_yaml(&mock_client(&server), &params)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Filter \"Bugs\" would be created.\nmethod: POST\n\
             path: /rest/api/3/filter\nbody:\n  jql: ''\n  name: Bugs\n"
        );
    }

    #[tokio::test]
    async fn filter_create_dry_run_fails_as_jira_would() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "7", "name": "Bugs"}])),
            )
            .mount(&server)
            .await;
        let params: FilterCreateParams =
            serde_json::from_value(serde_json::json!({"name": "Bugs", "jql": "", "dry_run": true}))
                .unwrap();
        let err = filter_create_yaml(&mock_client(&server), &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already have a filter"), "{err}");
    }
}
