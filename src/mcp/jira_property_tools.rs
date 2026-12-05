//! MCP tool handlers for Jira entity properties on issues, projects, comments
//! and users (rust-works/jiraiya#453).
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
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_property::{JiraPropertyEntity, JiraPropertyWriteOutcome};
use crate::cli::atlassian::helpers::create_client;

/// Which Jira entity owns the property.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JiraPropertyEntityType {
    /// A Jira issue (`entity_id` is an issue key or ID, e.g. `PROJ-123`).
    Issue,
    /// A Jira project (`entity_id` is a project key or ID, e.g. `PROJ`).
    Project,
    /// A Jira issue comment (`entity_id` is the numeric comment ID).
    Comment,
    /// A Jira user (`entity_id` is an account ID, or `me` for the authenticated
    /// user; Jira Cloud only).
    User,
}

impl JiraPropertyEntityType {
    /// Combines this entity type with `entity_id` into a [`JiraPropertyEntity`].
    fn into_entity(self, entity_id: String) -> JiraPropertyEntity {
        match self {
            Self::Issue => JiraPropertyEntity::Issue(entity_id),
            Self::Project => JiraPropertyEntity::Project(entity_id),
            Self::Comment => JiraPropertyEntity::Comment(entity_id),
            Self::User => JiraPropertyEntity::User(entity_id),
        }
    }
}

/// Parameters for the `jira_property_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraPropertyListParams {
    /// Entity kind: `issue`, `project`, `comment`, or `user`.
    pub entity_type: JiraPropertyEntityType,
    /// Entity identifier: issue key/ID, project key/ID, comment ID, or user
    /// account ID (or `me`).
    pub entity_id: String,
}

/// Parameters for the `jira_property_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraPropertyGetParams {
    /// Entity kind: `issue`, `project`, `comment`, or `user`.
    pub entity_type: JiraPropertyEntityType,
    /// Entity identifier: issue key/ID, project key/ID, comment ID, or user
    /// account ID (or `me`).
    pub entity_id: String,
    /// The property key to fetch.
    pub property_key: String,
}

/// Parameters for the `jira_property_set` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraPropertySetParams {
    /// Entity kind: `issue`, `project`, `comment`, or `user`.
    pub entity_type: JiraPropertyEntityType,
    /// Entity identifier: issue key/ID, project key/ID, comment ID, or user
    /// account ID (or `me`).
    pub entity_id: String,
    /// The property key to create or update.
    pub property_key: String,
    /// The JSON value to store (object, array, string, number, boolean, or null).
    pub value: serde_json::Value,
    /// When `true`, return the would-be PUT request without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_property_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraPropertyDeleteParams {
    /// Entity kind: `issue`, `project`, `comment`, or `user`.
    pub entity_type: JiraPropertyEntityType,
    /// Entity identifier: issue key/ID, project key/ID, comment ID, or user
    /// account ID (or `me`).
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

/// Result returned by `jira_property_set`.
#[derive(Serialize)]
struct SetPropertyView<'a> {
    entity: String,
    key: &'a str,
    outcome: JiraPropertyWriteOutcome,
}

/// Result returned by `jira_property_delete`.
#[derive(Serialize)]
struct DeletePropertyView<'a> {
    deleted: bool,
    entity: String,
    key: &'a str,
}

pub(crate) async fn property_list_yaml(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
) -> Result<String> {
    let keys = client.list_jira_entity_properties(entity).await?;
    serde_norway::to_string(&keys).context("Failed to serialize Jira property keys as YAML")
}

pub(crate) async fn property_get_yaml(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
) -> Result<String> {
    let prop = client
        .get_jira_entity_property(entity, property_key)
        .await?;
    serde_norway::to_string(&prop).context("Failed to serialize Jira entity property as YAML")
}

pub(crate) async fn property_set_yaml(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
    value: &serde_json::Value,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let path = client
            .resolve_jira_property_path(entity, Some(property_key))
            .await?;
        return dry_run_request_yaml("PUT", path, Some(value.clone()));
    }
    let outcome = client
        .set_jira_entity_property(entity, property_key, value)
        .await?;
    let view = SetPropertyView {
        entity: entity.display_target(),
        key: property_key,
        outcome,
    };
    serde_norway::to_string(&view).context("Failed to serialize Jira property write result as YAML")
}

/// Refuses an unconfirmed delete. Checked before loading credentials when
/// `dry_run` is false.
fn ensure_delete_confirmed(
    entity: &JiraPropertyEntity,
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
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let path = client
            .resolve_jira_property_path(entity, Some(property_key))
            .await?;
        let existing = client
            .get_jira_entity_property(entity, property_key)
            .await?;
        return dry_run_delete_yaml(&format!("property {} on {entity}", existing.key), path);
    }
    ensure_delete_confirmed(entity, property_key, confirm)?;
    client
        .delete_jira_entity_property(entity, property_key)
        .await?;
    let view = DeletePropertyView {
        deleted: true,
        entity: entity.display_target(),
        key: property_key,
    };
    serde_norway::to_string(&view)
        .context("Failed to serialize Jira property delete result as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_property_tool_router` fn.
#[tool_router(router = jira_property_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list entity property keys on a Jira issue, project, comment, or user.
    #[tool(
        description = "List entity property keys on a Jira issue, project, comment, or user. \
                       For `user`, `entity_id` is an account ID or `me` (Jira Cloud only). \
                       Returns YAML list of `{key, self}`. Mirrors `jiraiya jira property list`.",
        annotations(
            title = "List Jira entity properties",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_property_list(
        &self,
        Parameters(params): Parameters<JiraPropertyListParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            let (client, _) = create_client()?;
            property_list_yaml(&client, &entity).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: get one entity property value on a Jira issue, project, comment, or user.
    #[tool(
        description = "Read a single Jira entity property value by `property_key` on an issue, \
                       project, comment, or user (`me` supported for `user` on Jira Cloud). \
                       Returns YAML `{key, value}`. Mirrors `jiraiya jira property get`.",
        annotations(
            title = "Get a Jira entity property",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_property_get(
        &self,
        Parameters(params): Parameters<JiraPropertyGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            let (client, _) = create_client()?;
            property_get_yaml(&client, &entity, &params.property_key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create or update an entity property on a Jira issue, project, comment, or user.
    #[tool(
        description = "Create or update a Jira entity property on an issue, project, comment, or \
                       user (`me` supported for `user` on Jira Cloud). `value` may be any valid \
                       JSON value. Pass `dry_run: true` to preview the PUT request without writing. \
                       Returns YAML `{entity, key, outcome}` (`created` or `updated`). \
                       Mirrors `jiraiya jira property set`.",
        annotations(
            title = "Set a Jira entity property",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_property_set(
        &self,
        Parameters(params): Parameters<JiraPropertySetParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            let (client, _) = create_client()?;
            property_set_yaml(
                &client,
                &entity,
                &params.property_key,
                &params.value,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: delete an entity property on a Jira issue, project, comment, or user.
    #[tool(
        description = "Delete a Jira entity property by `property_key` on an issue, project, \
                       comment, or user (`me` supported for `user` on Jira Cloud). Requires \
                       `confirm: true` unless `dry_run: true` is set to preview the DELETE \
                       request without deleting anything. Returns YAML \
                       `{deleted: true, entity, key}`. Mirrors `jiraiya jira property delete`.",
        annotations(
            title = "Delete a Jira entity property",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_property_delete(
        &self,
        Parameters(params): Parameters<JiraPropertyDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let entity = params.entity_type.into_entity(params.entity_id);
        let yaml = (async {
            if !params.dry_run {
                ensure_delete_confirmed(&entity, &params.property_key, params.confirm)?;
            }
            let (client, _) = create_client()?;
            property_delete_yaml(
                &client,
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
    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@example.com", "token").unwrap()
    }

    #[test]
    fn entity_type_conversions() {
        assert_eq!(
            JiraPropertyEntityType::Issue.into_entity("P-1".into()),
            JiraPropertyEntity::Issue("P-1".into())
        );
        assert_eq!(
            JiraPropertyEntityType::Project.into_entity("P".into()),
            JiraPropertyEntity::Project("P".into())
        );
        assert_eq!(
            JiraPropertyEntityType::Comment.into_entity("9".into()),
            JiraPropertyEntity::Comment("9".into())
        );
        assert_eq!(
            JiraPropertyEntityType::User.into_entity("me".into()),
            JiraPropertyEntity::User("me".into())
        );
    }

    #[tokio::test]
    async fn yaml_helpers_cover_crud_dry_run_and_errors() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let entity = JiraPropertyEntity::Issue("PROJ-1".into());

        // Dry run set sends no network calls for issues.
        let dry_set = property_set_yaml(&client, &entity, "k", &serde_json::json!({"a": 1}), true)
            .await
            .unwrap();
        assert!(dry_set.contains("dry_run: true"), "{dry_set}");
        assert!(dry_set.contains("method: PUT"), "{dry_set}");
        assert!(
            dry_set.contains("/rest/api/3/issue/PROJ-1/properties/k"),
            "{dry_set}"
        );

        // Dry run delete of a missing property fails (it reads the target first).
        assert!(property_delete_yaml(&client, &entity, "k", false, true)
            .await
            .is_err());

        // Unconfirmed delete is refused before any HTTP request.
        let unconfirmed = property_delete_yaml(&client, &entity, "k", false, false)
            .await
            .unwrap_err();
        assert!(unconfirmed.to_string().contains("confirm: true"));

        // API errors propagate.
        assert!(property_list_yaml(&client, &entity).await.is_err());
        assert!(property_get_yaml(&client, &entity, "k").await.is_err());
        assert!(
            property_set_yaml(&client, &entity, "k", &serde_json::json!(1), false)
                .await
                .is_err()
        );
        assert!(property_delete_yaml(&client, &entity, "k", true, false)
            .await
            .is_err());

        // Real responses.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"keys": [{"key": "k"}]})),
            )
            .mount(&server)
            .await;
        let listed = property_list_yaml(&client, &entity).await.unwrap();
        assert!(listed.contains("key: k"), "{listed}");

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/k"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "k", "value": "v"})),
            )
            .mount(&server)
            .await;
        let got = property_get_yaml(&client, &entity, "k").await.unwrap();
        assert!(got.contains("value: v"), "{got}");

        // Dry run delete succeeds when the property exists, sending no DELETE.
        let dry_del = property_delete_yaml(&client, &entity, "k", false, true)
            .await
            .unwrap();
        assert!(dry_del.contains("dry_run: true"), "{dry_del}");
        assert!(dry_del.contains("method: DELETE"), "{dry_del}");
        assert!(
            dry_del.contains("/rest/api/3/issue/PROJ-1/properties/k"),
            "{dry_del}"
        );

        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/k"))
            .and(body_json(serde_json::json!("v")))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let set = property_set_yaml(&client, &entity, "k", &serde_json::json!("v"), false)
            .await
            .unwrap();
        assert!(set.contains("outcome: created"), "{set}");

        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/k"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let del = property_delete_yaml(&client, &entity, "k", true, false)
            .await
            .unwrap();
        assert!(del.contains("deleted: true"), "{del}");
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn mcp_handlers_return_success() {
        let server = MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/properties"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"keys": [{"key": "p"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/properties/p"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "p", "value": 1})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/project/PROJ/properties/p"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/project/PROJ/properties/p"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let list_res = srv
            .jira_property_list(Parameters(JiraPropertyListParams {
                entity_type: JiraPropertyEntityType::Project,
                entity_id: "PROJ".into(),
            }))
            .await
            .unwrap();
        let get_res = srv
            .jira_property_get(Parameters(JiraPropertyGetParams {
                entity_type: JiraPropertyEntityType::Project,
                entity_id: "PROJ".into(),
                property_key: "p".into(),
            }))
            .await
            .unwrap();
        let set_res = srv
            .jira_property_set(Parameters(JiraPropertySetParams {
                entity_type: JiraPropertyEntityType::Project,
                entity_id: "PROJ".into(),
                property_key: "p".into(),
                value: serde_json::json!(1),
                dry_run: false,
            }))
            .await
            .unwrap();
        // Unconfirmed delete through handler fails before calling API.
        assert!(srv
            .jira_property_delete(Parameters(JiraPropertyDeleteParams {
                entity_type: JiraPropertyEntityType::Project,
                entity_id: "PROJ".into(),
                property_key: "p".into(),
                confirm: false,
                dry_run: false,
            }))
            .await
            .is_err());

        let del_res = srv
            .jira_property_delete(Parameters(JiraPropertyDeleteParams {
                entity_type: JiraPropertyEntityType::Project,
                entity_id: "PROJ".into(),
                property_key: "p".into(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();

        for result in [list_res, get_res, set_res, del_res] {
            assert!(!result.is_error.unwrap_or(false));
        }
    }
}
