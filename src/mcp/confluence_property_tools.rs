//! MCP tool handlers for Confluence content and space properties on pages,
//! blog posts, comments, and spaces (rust-works/jiraiya#466).
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper so tests can drive it directly against a `wiremock` server.

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::dry_run::{dry_run_delete_yaml, dry_run_request_yaml};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, write_result};
use crate::atlassian::confluence_api::{
    ConfluenceApi, ConfluencePropertyEntity, ConfluencePropertyWriteOutcome,
    DEFAULT_PROPERTY_LIST_LIMIT,
};
use crate::cli::atlassian::helpers::create_client;

/// Which Confluence entity owns the property.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConfluencePropertyEntityType {
    /// A Confluence page (`entity_id` is the numeric page ID).
    Page,
    /// A Confluence blog post (`entity_id` is the numeric blog post ID).
    Blog,
    /// A Confluence footer or inline comment (`entity_id` is the numeric comment ID).
    Comment,
    /// A Confluence space (`entity_id` is a space key like `ENG` or a numeric space ID).
    Space,
}

impl ConfluencePropertyEntityType {
    /// Combines this entity type with `entity_id` into a [`ConfluencePropertyEntity`].
    fn into_entity(self, entity_id: String) -> ConfluencePropertyEntity {
        match self {
            Self::Page => ConfluencePropertyEntity::Page(entity_id),
            Self::Blog => ConfluencePropertyEntity::Blog(entity_id),
            Self::Comment => ConfluencePropertyEntity::Comment(entity_id),
            Self::Space => ConfluencePropertyEntity::Space(entity_id),
        }
    }
}

/// Parameters for the `confluence_property_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePropertyListParams {
    /// Entity kind: `page`, `blog`, `comment`, or `space`.
    pub entity_type: ConfluencePropertyEntityType,
    /// Entity identifier: page ID, blog post ID, comment ID, or space key/ID.
    pub entity_id: String,
    /// Optional exact property key filter.
    #[serde(default)]
    pub property_key: Option<String>,
    /// Maximum number of properties to return (default 50; 0 for unlimited).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for the `confluence_property_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePropertyGetParams {
    /// Entity kind: `page`, `blog`, `comment`, or `space`.
    pub entity_type: ConfluencePropertyEntityType,
    /// Entity identifier: page ID, blog post ID, comment ID, or space key/ID.
    pub entity_id: String,
    /// The property key to fetch.
    pub property_key: String,
}

/// Parameters for the `confluence_property_set` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePropertySetParams {
    /// Entity kind: `page`, `blog`, `comment`, or `space`.
    pub entity_type: ConfluencePropertyEntityType,
    /// Entity identifier: page ID, blog post ID, comment ID, or space key/ID.
    pub entity_id: String,
    /// The property key to create or update.
    pub property_key: String,
    /// The JSON value to store (object, array, string, number, boolean, or null).
    pub value: serde_json::Value,
    /// Optional version message recorded when updating an existing property.
    #[serde(default)]
    pub message: Option<String>,
    /// When `true`, return the would-be POST or PUT request without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_property_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePropertyDeleteParams {
    /// Entity kind: `page`, `blog`, `comment`, or `space`.
    pub entity_type: ConfluencePropertyEntityType,
    /// Entity identifier: page ID, blog post ID, comment ID, or space key/ID.
    pub entity_id: String,
    /// The property key to delete.
    pub property_key: String,
    /// Must be `true` to confirm deleting the property (ignored when `dry_run: true`).
    #[serde(default)]
    pub confirm: bool,
    /// When `true`, return the would-be DELETE request without deleting anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Result returned by `confluence_property_set`.
#[derive(Serialize)]
struct SetPropertyView<'a> {
    entity: String,
    id: String,
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    outcome: ConfluencePropertyWriteOutcome,
}

/// Result returned by `confluence_property_delete`.
#[derive(Serialize)]
struct DeletePropertyView<'a> {
    deleted: bool,
    entity: String,
    id: String,
    key: &'a str,
}

pub(crate) async fn property_list_yaml(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    key_filter: Option<&str>,
    limit: usize,
) -> Result<String> {
    let page = api.list_properties(entity, key_filter, limit).await?;
    serde_norway::to_string(&page).context("Failed to serialize Confluence properties as YAML")
}

pub(crate) async fn property_get_yaml(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
) -> Result<String> {
    let prop = api.get_property(entity, property_key).await?;
    serde_norway::to_string(&prop).context("Failed to serialize Confluence property as YAML")
}

pub(crate) async fn property_set_yaml(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    value: &serde_json::Value,
    message: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let plan = api
            .plan_set_property(entity, property_key, value, message)
            .await?;
        return dry_run_request_yaml(plan.method, plan.path, Some(plan.body));
    }
    let (saved, outcome) = api
        .set_property(entity, property_key, value, message)
        .await?;
    let view = SetPropertyView {
        entity: entity.display_target(),
        id: saved.id.clone(),
        key: property_key,
        version: saved.version_number(),
        outcome,
    };
    serde_norway::to_string(&view)
        .context("Failed to serialize Confluence property write result as YAML")
}

/// Refuses an unconfirmed delete. Checked before loading credentials when
/// `dry_run` is false.
fn ensure_delete_confirmed(
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    confirm: bool,
) -> Result<()> {
    if confirm {
        return Ok(());
    }
    bail!(
        "Refusing to delete property {property_key} on {entity}: pass `confirm: true` to \
         authorise this irreversible operation."
    );
}

pub(crate) async fn property_delete_yaml(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let plan = api.plan_delete_property(entity, property_key).await?;
        return dry_run_delete_yaml(
            &format!(
                "property {} (id {}) on {entity}",
                plan.property.key, plan.property.id
            ),
            plan.path,
        );
    }
    ensure_delete_confirmed(entity, property_key, confirm)?;
    let deleted = api.delete_property(entity, property_key).await?;
    let view = DeletePropertyView {
        deleted: true,
        entity: entity.display_target(),
        id: deleted.id,
        key: property_key,
    };
    serde_norway::to_string(&view)
        .context("Failed to serialize Confluence property delete result as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_property_tool_router` fn.
#[tool_router(router = confluence_property_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list content or space properties on a Confluence page, blog post, comment, or space.
    #[tool(
        description = "List Confluence Cloud properties on a page, blog post, comment, or space. \
                       For `space`, `entity_id` is a space key (e.g. `ENG`) or numeric space ID. \
                       Returns YAML `{results, has_more}`. \
                       Mirrors `jiraiya confluence property list`.",
        annotations(
            title = "List Confluence properties",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_property_list(
        &self,
        Parameters(params): Parameters<ConfluencePropertyListParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let limit = params.limit.unwrap_or(DEFAULT_PROPERTY_LIST_LIMIT);
        let yaml = (async {
            let (client, _) = create_client()?;
            let api = ConfluenceApi::new(client);
            property_list_yaml(&api, &entity, params.property_key.as_deref(), limit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: get one property by key on a Confluence page, blog post, comment, or space.
    #[tool(
        description = "Read a single Confluence Cloud property by `property_key` on a page, \
                       blog post, comment, or space. Returns YAML `{id, key, value, version}`. \
                       Mirrors `jiraiya confluence property get`.",
        annotations(
            title = "Get a Confluence property",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_property_get(
        &self,
        Parameters(params): Parameters<ConfluencePropertyGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            let (client, _) = create_client()?;
            let api = ConfluenceApi::new(client);
            property_get_yaml(&api, &entity, &params.property_key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create or update a property on a Confluence page, blog post, comment, or space.
    #[tool(
        description = "Create or update a Confluence Cloud property on a page, blog post, \
                       comment, or space. `value` may be any valid JSON value. Updating an \
                       existing key automatically increments `version.number` (and records \
                       `message` when provided). Pass `dry_run: true` to preview the POST or \
                       PUT request without writing. Returns YAML `{entity, id, key, version, \
                       outcome}` (`created` or `updated`). \
                       Mirrors `jiraiya confluence property set`.",
        annotations(
            title = "Set a Confluence property",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_property_set(
        &self,
        Parameters(params): Parameters<ConfluencePropertySetParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            let (client, _) = create_client()?;
            let api = ConfluenceApi::new(client);
            property_set_yaml(
                &api,
                &entity,
                &params.property_key,
                &params.value,
                params.message.as_deref(),
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: delete a property by key on a Confluence page, blog post, comment, or space.
    #[tool(
        description = "Delete a Confluence Cloud property by `property_key` on a page, blog post, \
                       comment, or space. Requires `confirm: true` unless `dry_run: true` is set \
                       to preview the DELETE request without deleting anything. Returns YAML \
                       `{deleted: true, entity, id, key}`. \
                       Mirrors `jiraiya confluence property delete`.",
        annotations(
            title = "Delete a Confluence property",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_property_delete(
        &self,
        Parameters(params): Parameters<ConfluencePropertyDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            if !params.dry_run {
                ensure_delete_confirmed(&entity, &params.property_key, params.confirm)?;
            }
            let (client, _) = create_client()?;
            let api = ConfluenceApi::new(client);
            property_delete_yaml(
                &api,
                &entity,
                &params.property_key,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;

    fn mock_api(base_url: &str) -> ConfluenceApi {
        let client = AtlassianClient::new(base_url, "user@example.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    fn prop_json(id: &str, key: &str, value: serde_json::Value, version: u64) -> serde_json::Value {
        json!({
            "id": id,
            "key": key,
            "value": value,
            "version": { "number": version }
        })
    }

    #[test]
    fn entity_type_conversions() {
        assert_eq!(
            ConfluencePropertyEntityType::Page.into_entity("1".into()),
            ConfluencePropertyEntity::Page("1".into())
        );
        assert_eq!(
            ConfluencePropertyEntityType::Blog.into_entity("2".into()),
            ConfluencePropertyEntity::Blog("2".into())
        );
        assert_eq!(
            ConfluencePropertyEntityType::Comment.into_entity("3".into()),
            ConfluencePropertyEntity::Comment("3".into())
        );
        assert_eq!(
            ConfluencePropertyEntityType::Space.into_entity("ENG".into()),
            ConfluencePropertyEntity::Space("ENG".into())
        );
    }

    #[tokio::test]
    async fn list_get_set_and_delete_yaml_round_trip() {
        let server = MockServer::start().await;
        let api = mock_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [prop_json("11", "k", json!({"a": 1}), 1)]
            })))
            .mount(&server)
            .await;

        let list_yaml = property_list_yaml(&api, &page, None, 50).await.unwrap();
        assert!(list_yaml.contains("key: k"));
        assert!(list_yaml.contains("has_more: false"));

        let get_yaml = property_get_yaml(&api, &page, "k").await.unwrap();
        assert!(get_yaml.contains("id: '11'") || get_yaml.contains("id: \"11\""));

        // Dry-run update
        let set_dry = property_set_yaml(&api, &page, "k", &json!({"a": 2}), Some("upd"), true)
            .await
            .unwrap();
        assert!(set_dry.contains("dry_run: true"));
        assert!(set_dry.contains("method: PUT"));
        assert!(set_dry.contains("/wiki/api/v2/pages/100/properties/11"));

        // Real update
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .and(body_json(json!({
                "key": "k",
                "value": {"a": 2},
                "version": {"number": 2, "message": "upd"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(prop_json(
                "11",
                "k",
                json!({"a": 2}),
                2,
            )))
            .mount(&server)
            .await;

        let set_yaml = property_set_yaml(&api, &page, "k", &json!({"a": 2}), Some("upd"), false)
            .await
            .unwrap();
        assert!(set_yaml.contains("outcome: updated"));
        assert!(set_yaml.contains("version: 2"));

        // Delete refused without confirm
        let err = property_delete_yaml(&api, &page, "k", false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"));

        // Delete dry-run
        let del_dry = property_delete_yaml(&api, &page, "k", false, true)
            .await
            .unwrap();
        assert!(del_dry.contains("dry_run: true"));
        assert!(del_dry.contains("/wiki/api/v2/pages/100/properties/11"));

        // Delete confirmed
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let del_yaml = property_delete_yaml(&api, &page, "k", true, false)
            .await
            .unwrap();
        assert!(del_yaml.contains("deleted: true"));
    }

    #[tokio::test]
    async fn set_yaml_creates_when_absent() {
        let server = MockServer::start().await;
        let api = mock_api(&server.uri());
        let space = ConfluencePropertyEntity::Space("999".into());

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(query_param("key", "new.key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(body_json(json!({"key": "new.key", "value": true})))
            .respond_with(ResponseTemplate::new(201).set_body_json(prop_json(
                "33",
                "new.key",
                json!(true),
                1,
            )))
            .mount(&server)
            .await;

        let out = property_set_yaml(&api, &space, "new.key", &json!(true), None, false)
            .await
            .unwrap();
        assert!(out.contains("outcome: created"));
    }

    #[tokio::test]
    async fn mcp_delete_refuses_without_confirm_before_loading_credentials() {
        let server = JiraiyaServer::new();
        let err = server
            .confluence_property_delete(Parameters(ConfluencePropertyDeleteParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
                confirm: false,
                dry_run: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("confirm: true"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn mcp_handlers_round_trip_through_wiremock() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server_mock = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server_mock.uri());
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [prop_json("11", "k", json!({"v": 1}), 1)]
            })))
            .mount(&server_mock)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .respond_with(ResponseTemplate::new(200).set_body_json(prop_json(
                "11",
                "k",
                json!({"v": 2}),
                2,
            )))
            .mount(&server_mock)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server_mock)
            .await;

        let mcp = JiraiyaServer::new();

        let listed = mcp
            .confluence_property_list(Parameters(ConfluencePropertyListParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: None,
                limit: Some(10),
            }))
            .await
            .unwrap();
        assert_ne!(listed.is_error, Some(true));

        let fetched = mcp
            .confluence_property_get(Parameters(ConfluencePropertyGetParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
            }))
            .await
            .unwrap();
        assert_ne!(fetched.is_error, Some(true));

        let set_dry = mcp
            .confluence_property_set(Parameters(ConfluencePropertySetParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
                value: json!({"v": 2}),
                message: Some("bump".into()),
                dry_run: true,
            }))
            .await
            .unwrap();
        assert_ne!(set_dry.is_error, Some(true));

        let set_real = mcp
            .confluence_property_set(Parameters(ConfluencePropertySetParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
                value: json!({"v": 2}),
                message: None,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_ne!(set_real.is_error, Some(true));

        let del_dry = mcp
            .confluence_property_delete(Parameters(ConfluencePropertyDeleteParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert_ne!(del_dry.is_error, Some(true));

        let del_real = mcp
            .confluence_property_delete(Parameters(ConfluencePropertyDeleteParams {
                entity_type: ConfluencePropertyEntityType::Page,
                entity_id: "100".into(),
                property_key: "k".into(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_ne!(del_real.is_error, Some(true));
    }
}
