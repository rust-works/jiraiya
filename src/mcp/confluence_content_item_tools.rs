//! MCP tool handlers for Confluence Cloud whiteboards, databases and Smart
//! Links (embeds): create, get and trash-only delete (rust-works/jiraiya#465).
//!
//! Mirrors `jiraiya confluence whiteboard|database|smart-link create|get|delete`.

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::atlassian::confluence_api::{content_item_path, ConfluenceApi};
use crate::atlassian::confluence_types::{NewContentItemOptions, TreeContentKind};
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::dry_run::{dry_run_deletes_yaml, dry_run_request_yaml};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, write_result};

// ── Parameter structs ───────────────────────────────────────────────

/// Parameters for the `confluence_whiteboard_create` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWhiteboardCreateParams {
    /// Key of the space to create the whiteboard in (e.g. `ENG`).
    pub space_key: String,
    /// Whiteboard title. Must not be blank.
    pub title: String,
    /// ID of the parent page, folder or content item (e.g. `12345678`).
    /// Omitted, Confluence puts the whiteboard under the space's home page.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Create a private whiteboard that only you can view and edit. Defaults to
    /// `false`.
    #[serde(default)]
    pub private: bool,
    /// Optional Confluence whiteboard template key (e.g. `2x2-prioritization`,
    /// `kanban-board`).
    #[serde(default)]
    pub template_key: Option<String>,
    /// Optional locale for `template_key` (e.g. `en-US`, `de-DE`). Requires
    /// `template_key`.
    #[serde(default)]
    pub locale: Option<String>,
    /// Makes the create's checks (title, options, space, parent) and returns
    /// the request that would be sent (method, path, body) without creating the
    /// whiteboard. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_whiteboard_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWhiteboardGetParams {
    /// Whiteboard ID (e.g. `12345678`), as `confluence_children` lists it with
    /// `type: whiteboard`.
    pub id: String,
}

/// Parameters for the `confluence_whiteboard_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWhiteboardDeleteParams {
    /// Whiteboard ID (e.g. `12345678`).
    pub id: String,
    /// Must be `true` to confirm moving this whiteboard to the trash. Not
    /// needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Reads the whiteboard and returns what the delete would do, and the
    /// request it would send, without deleting anything; fails where the delete
    /// would be refused. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_database_create` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceDatabaseCreateParams {
    /// Key of the space to create the database in (e.g. `ENG`).
    pub space_key: String,
    /// Database title. Must not be blank.
    pub title: String,
    /// ID of the parent page, folder or content item (e.g. `12345678`).
    /// Omitted, Confluence puts the database under the space's home page.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Create a private database that only you can view and edit. Defaults to
    /// `false`.
    #[serde(default)]
    pub private: bool,
    /// Makes the create's checks (title, space, parent) and returns the request
    /// that would be sent (method, path, body) without creating the database.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_database_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceDatabaseGetParams {
    /// Database ID (e.g. `12345678`), as `confluence_children` lists it with
    /// `type: database`.
    pub id: String,
}

/// Parameters for the `confluence_database_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceDatabaseDeleteParams {
    /// Database ID (e.g. `12345678`).
    pub id: String,
    /// Must be `true` to confirm moving this database to the trash. Not needed
    /// with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Reads the database and returns what the delete would do, and the request
    /// it would send, without deleting anything; fails where the delete would
    /// be refused. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_smart_link_create` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSmartLinkCreateParams {
    /// Key of the space to create the Smart Link in (e.g. `ENG`).
    pub space_key: String,
    /// Smart Link title. Must not be blank.
    pub title: String,
    /// Target `http://` or `https://` URL that the Smart Link embeds.
    pub embed_url: String,
    /// ID of the parent page, folder or content item (e.g. `12345678`).
    /// Omitted, Confluence puts the Smart Link under the space's home page.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Makes the create's checks (title, URL, space, parent) and returns the
    /// request that would be sent (method, path, body) without creating the
    /// Smart Link. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_smart_link_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSmartLinkGetParams {
    /// Smart Link (embed) ID (e.g. `12345678`), as `confluence_children` lists
    /// it with `type: embed`.
    pub id: String,
}

/// Parameters for the `confluence_smart_link_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSmartLinkDeleteParams {
    /// Smart Link (embed) ID (e.g. `12345678`).
    pub id: String,
    /// Must be `true` to confirm moving this Smart Link to the trash. Not
    /// needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Reads the Smart Link and returns what the delete would do, and the
    /// request it would send, without deleting anything; fails where the delete
    /// would be refused. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

// ── Shared helpers ──────────────────────────────────────────────────

/// Creates a whiteboard, database or Smart Link, or with `dry_run` returns the
/// checked request as YAML.
async fn content_item_create_text(
    api: &ConfluenceApi,
    kind: TreeContentKind,
    space_key: &str,
    title: &str,
    parent_id: Option<&str>,
    options: NewContentItemOptions,
    dry_run: bool,
) -> Result<String> {
    let new = api
        .check_new_content_item(kind, space_key, title, parent_id, options)
        .await?;
    if dry_run {
        return dry_run_request_yaml("POST", new.path(), Some(new.body()));
    }
    to_yaml(&api.create_content_item(&new).await?)
}

/// Runs a delete tool: refuses without `confirm` (unless `dry_run`) before
/// building the client.
async fn run_content_item_delete(
    kind: TreeContentKind,
    id: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        bail!(
            "{}_delete moves {} {id} to the trash — pass `confirm: true` to proceed.",
            kind.mcp_prefix(),
            kind.noun()
        );
    }
    let (client, _url) = create_client()?;
    content_item_delete_text(&ConfluenceApi::new(client), kind, id, dry_run).await
}

/// Moves a whiteboard, database or Smart Link to the trash, or with `dry_run`
/// returns what it would do.
async fn content_item_delete_text(
    api: &ConfluenceApi,
    kind: TreeContentKind,
    id: &str,
    dry_run: bool,
) -> Result<String> {
    let noun = kind.noun();
    if dry_run {
        let item = api
            .plan_content_item_delete(kind, id)
            .await
            .with_context(|| format!("Deleting {noun} {id} would be refused"))?;
        return dry_run_deletes_yaml(
            format!(
                "{} {id} ({}) would be moved to the trash. Any child content under it would move \
                 up to {}, not be deleted.",
                kind.capitalized(),
                item.title,
                item.children_destination()
            ),
            vec![content_item_path(kind, id)?],
        );
    }
    let item = api.delete_content_item(kind, id).await?;
    Ok(format!(
        "Moved {noun} {id} ({}) to the trash. Any child content under it moved up to {}.",
        item.title,
        item.children_destination()
    ))
}

// ── MCP tool router ─────────────────────────────────────────────────

#[tool_router(router = confluence_content_item_tool_router, vis = "pub(crate)")]
impl JiraiyaServer {
    /// Tool: create a Confluence whiteboard.
    #[tool(
        description = "Create a Confluence Cloud whiteboard in a space, optionally under a parent \
                       page, folder or content item (`parent_id`), as a private whiteboard \
                       (`private: true`), or from a whiteboard template (`template_key`, with \
                       optional `locale`). Returns the created whiteboard as YAML (`id`, `type`, \
                       `title`, `status`, `space_key`, `space_id`, `parent_id`, `parent_type`, \
                       `url`). Set `dry_run: true` to run the checks and return the request that \
                       would be sent without creating anything. Confluence Cloud only. Mirrors \
                       `jiraiya confluence whiteboard create`.",
        annotations(
            title = "Create Confluence whiteboard",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_whiteboard_create(
        &self,
        Parameters(params): Parameters<ConfluenceWhiteboardCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            content_item_create_text(
                &ConfluenceApi::new(client),
                TreeContentKind::Whiteboard,
                &params.space_key,
                &params.title,
                params.parent_id.as_deref(),
                NewContentItemOptions {
                    private: params.private,
                    template_key: params.template_key.clone(),
                    locale: params.locale.clone(),
                    embed_url: None,
                },
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show a Confluence whiteboard.
    #[tool(
        description = "Fetch a Confluence Cloud whiteboard by ID (e.g. \"12345678\"; \
                       `confluence_children` lists whiteboards with `type: whiteboard`). Returns \
                       YAML: `id`, `type`, `title`, `status`, `space_key`, `space_id`, \
                       `parent_id`, `parent_type`, `author_id`, `owner_id`, `created_at`, \
                       `ancestors` (from the top of the space down to the parent, for current \
                       whiteboards) and `url`. Confluence Cloud only. Mirrors `jiraiya confluence \
                       whiteboard get`.",
        annotations(
            title = "Get Confluence whiteboard",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_whiteboard_get(
        &self,
        Parameters(params): Parameters<ConfluenceWhiteboardGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            to_yaml(
                &ConfluenceApi::new(client)
                    .get_content_item(TreeContentKind::Whiteboard, &params.id)
                    .await?,
            )
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: move a Confluence whiteboard to the trash. Requires `confirm: true`.
    #[tool(
        description = "Move a Confluence Cloud whiteboard to the space's trash. Only the \
                       whiteboard is deleted: any child content under it moves up to its parent. \
                       A whiteboard already in the trash (or in any status other than `current`) \
                       is refused: this tool never purges. Requires `confirm: true`. Set \
                       `dry_run: true` (no `confirm` needed) to read the whiteboard and return \
                       what the delete would do and the request it would send without deleting \
                       anything. Confluence Cloud only. Mirrors `jiraiya confluence whiteboard \
                       delete --force` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence whiteboard",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_whiteboard_delete(
        &self,
        Parameters(params): Parameters<ConfluenceWhiteboardDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_content_item_delete(
            TreeContentKind::Whiteboard,
            &params.id,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: create a Confluence database.
    #[tool(
        description = "Create a Confluence Cloud database in a space, optionally under a parent \
                       page, folder or content item (`parent_id`), or as a private database \
                       (`private: true`). Returns the created database as YAML (`id`, `type`, \
                       `title`, `status`, `space_key`, `space_id`, `parent_id`, `parent_type`, \
                       `url`). Set `dry_run: true` to run the checks and return the request that \
                       would be sent without creating anything. Confluence Cloud only. Mirrors \
                       `jiraiya confluence database create`.",
        annotations(
            title = "Create Confluence database",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_database_create(
        &self,
        Parameters(params): Parameters<ConfluenceDatabaseCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            content_item_create_text(
                &ConfluenceApi::new(client),
                TreeContentKind::Database,
                &params.space_key,
                &params.title,
                params.parent_id.as_deref(),
                NewContentItemOptions {
                    private: params.private,
                    ..NewContentItemOptions::default()
                },
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show a Confluence database.
    #[tool(
        description = "Fetch a Confluence Cloud database by ID (e.g. \"12345678\"; \
                       `confluence_children` lists databases with `type: database`). Returns \
                       YAML: `id`, `type`, `title`, `status`, `space_key`, `space_id`, \
                       `parent_id`, `parent_type`, `author_id`, `owner_id`, `created_at`, \
                       `ancestors` (from the top of the space down to the parent, for current \
                       databases) and `url`. Confluence Cloud only. Mirrors `jiraiya confluence \
                       database get`.",
        annotations(
            title = "Get Confluence database",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_database_get(
        &self,
        Parameters(params): Parameters<ConfluenceDatabaseGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            to_yaml(
                &ConfluenceApi::new(client)
                    .get_content_item(TreeContentKind::Database, &params.id)
                    .await?,
            )
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: move a Confluence database to the trash. Requires `confirm: true`.
    #[tool(
        description = "Move a Confluence Cloud database to the space's trash. Only the database \
                       is deleted: any child content under it moves up to its parent. A database \
                       already in the trash (or in any status other than `current`) is refused: \
                       this tool never purges. Requires `confirm: true`. Set `dry_run: true` (no \
                       `confirm` needed) to read the database and return what the delete would do \
                       and the request it would send without deleting anything. Confluence Cloud \
                       only. Mirrors `jiraiya confluence database delete --force` (and \
                       `--dry-run`).",
        annotations(
            title = "Delete Confluence database",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_database_delete(
        &self,
        Parameters(params): Parameters<ConfluenceDatabaseDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_content_item_delete(
            TreeContentKind::Database,
            &params.id,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: create a Confluence Smart Link (embed) in the content tree.
    #[tool(
        description = "Create a Confluence Cloud Smart Link (embed) in the content tree for an \
                       `http://` or `https://` target URL (`embed_url`), optionally under a \
                       parent page, folder or content item (`parent_id`). Returns the created \
                       Smart Link as YAML (`id`, `type: embed`, `title`, `status`, `space_key`, \
                       `space_id`, `parent_id`, `parent_type`, `embed_url`, `url`). Set `dry_run: \
                       true` to run the checks and return the request that would be sent without \
                       creating anything. Confluence Cloud only. Mirrors `jiraiya confluence \
                       smart-link create`.",
        annotations(
            title = "Create Confluence Smart Link",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_smart_link_create(
        &self,
        Parameters(params): Parameters<ConfluenceSmartLinkCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            content_item_create_text(
                &ConfluenceApi::new(client),
                TreeContentKind::SmartLink,
                &params.space_key,
                &params.title,
                params.parent_id.as_deref(),
                NewContentItemOptions {
                    embed_url: Some(params.embed_url.clone()),
                    ..NewContentItemOptions::default()
                },
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show a Confluence Smart Link (embed).
    #[tool(
        description = "Fetch a Confluence Cloud Smart Link (embed) by ID (e.g. \"12345678\"; \
                       `confluence_children` lists Smart Links with `type: embed`). Returns YAML: \
                       `id`, `type`, `title`, `status`, `space_key`, `space_id`, `parent_id`, \
                       `parent_type`, `embed_url`, `author_id`, `owner_id`, `created_at`, \
                       `ancestors` (from the top of the space down to the parent, for current \
                       Smart Links) and `url`. Confluence Cloud only. Mirrors `jiraiya confluence \
                       smart-link get`.",
        annotations(
            title = "Get Confluence Smart Link",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_smart_link_get(
        &self,
        Parameters(params): Parameters<ConfluenceSmartLinkGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            to_yaml(
                &ConfluenceApi::new(client)
                    .get_content_item(TreeContentKind::SmartLink, &params.id)
                    .await?,
            )
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: move a Confluence Smart Link (embed) to the trash. Requires `confirm: true`.
    #[tool(
        description = "Move a Confluence Cloud Smart Link (embed) to the space's trash. Only the \
                       Smart Link is deleted: any child content under it moves up to its parent. \
                       A Smart Link already in the trash (or in any status other than `current`) \
                       is refused: this tool never purges. Requires `confirm: true`. Set \
                       `dry_run: true` (no `confirm` needed) to read the Smart Link and return \
                       what the delete would do and the request it would send without deleting \
                       anything. Confluence Cloud only. Mirrors `jiraiya confluence smart-link \
                       delete --force` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence Smart Link",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_smart_link_delete(
        &self,
        Parameters(params): Parameters<ConfluenceSmartLinkDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_content_item_delete(
            TreeContentKind::SmartLink,
            &params.id,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn text_of(result: CallToolResult) -> String {
        result
            .content
            .into_iter()
            .filter_map(|c| match c {
                rmcp::model::ContentBlock::Text(t) => Some(t.text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn mount_space(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "98765", "key": "ENG", "name": "Engineering"}]
            })))
            .mount(server)
            .await;
    }

    async fn mount_item(server: &MockServer, kind: TreeContentKind, id: &str, status: &str) {
        let mut body = serde_json::json!({
            "id": id,
            "type": kind.content_type(),
            "title": "Demo",
            "status": status,
            "spaceId": "98765",
            "parentId": "100",
            "parentType": "page",
            "_links": { "webui": format!("/spaces/ENG/{}/{id}", kind.content_type()) }
        });
        if kind == TreeContentKind::SmartLink {
            body["embedUrl"] = serde_json::Value::String("https://example.com/spec".to_string());
        }
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{}/{id}", kind.collection())))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "98765", "key": "ENG", "name": "Engineering"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/api/v2/{}/{id}/ancestors",
                kind.collection()
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "100", "type": "page"}]
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn delete_refuses_without_confirm_before_building_client() {
        for kind in [
            TreeContentKind::Whiteboard,
            TreeContentKind::Database,
            TreeContentKind::SmartLink,
        ] {
            let err = run_content_item_delete(kind, "701", false, false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("pass `confirm: true`"), "{err}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn whiteboard_database_and_smart_link_tools_create_get_and_delete() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        for (kind, id) in [
            (TreeContentKind::Whiteboard, "701"),
            (TreeContentKind::Database, "702"),
            (TreeContentKind::SmartLink, "703"),
        ] {
            mount_item(&server, kind, id, "current").await;
            let mut created = serde_json::json!({
                "id": id,
                "type": kind.content_type(),
                "title": "Demo",
                "status": "current",
                "spaceId": "98765"
            });
            if kind == TreeContentKind::SmartLink {
                created["embedUrl"] =
                    serde_json::Value::String("https://example.com/spec".to_string());
            }
            Mock::given(method("POST"))
                .and(path(kind.create_path()))
                .respond_with(ResponseTemplate::new(200).set_body_json(created))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(path(format!("/wiki/api/v2/{}/{id}", kind.collection())))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let mcp = JiraiyaServer::new();

        // Dry-run create + real create + get + dry-run delete + confirmed delete for whiteboard.
        let dry = text_of(
            mcp.confluence_whiteboard_create(Parameters(ConfluenceWhiteboardCreateParams {
                space_key: "ENG".to_string(),
                title: "Demo".to_string(),
                private: true,
                template_key: Some("kanban-board".to_string()),
                locale: Some("en-US".to_string()),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(
            dry.contains("/wiki/api/v2/whiteboards?private=true"),
            "{dry}"
        );

        let created = text_of(
            mcp.confluence_whiteboard_create(Parameters(ConfluenceWhiteboardCreateParams {
                space_key: "ENG".to_string(),
                title: "Demo".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(created.contains("id: \"701\""), "{created}");

        let got = text_of(
            mcp.confluence_whiteboard_get(Parameters(ConfluenceWhiteboardGetParams {
                id: "701".to_string(),
            }))
            .await
            .unwrap(),
        );
        assert!(got.contains("type: whiteboard"), "{got}");
        assert!(got.contains("ancestors:"), "{got}");

        let del_dry = text_of(
            mcp.confluence_whiteboard_delete(Parameters(ConfluenceWhiteboardDeleteParams {
                id: "701".to_string(),
                confirm: false,
                dry_run: true,
            }))
            .await
            .unwrap(),
        );
        assert!(
            del_dry.contains("Whiteboard 701 (Demo) would be moved"),
            "{del_dry}"
        );
        assert!(
            del_dry.contains("/wiki/api/v2/whiteboards/701"),
            "{del_dry}"
        );

        let del = text_of(
            mcp.confluence_whiteboard_delete(Parameters(ConfluenceWhiteboardDeleteParams {
                id: "701".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap(),
        );
        assert!(
            del.contains("Moved whiteboard 701 (Demo) to the trash."),
            "{del}"
        );

        // Database create + get + delete.
        let created = text_of(
            mcp.confluence_database_create(Parameters(ConfluenceDatabaseCreateParams {
                space_key: "ENG".to_string(),
                title: "Demo".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(created.contains("id: \"702\""), "{created}");
        let got = text_of(
            mcp.confluence_database_get(Parameters(ConfluenceDatabaseGetParams {
                id: "702".to_string(),
            }))
            .await
            .unwrap(),
        );
        assert!(got.contains("type: database"), "{got}");
        let del = text_of(
            mcp.confluence_database_delete(Parameters(ConfluenceDatabaseDeleteParams {
                id: "702".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap(),
        );
        assert!(
            del.contains("Moved database 702 (Demo) to the trash."),
            "{del}"
        );

        // Smart Link create + get + delete.
        let created = text_of(
            mcp.confluence_smart_link_create(Parameters(ConfluenceSmartLinkCreateParams {
                space_key: "ENG".to_string(),
                title: "Demo".to_string(),
                embed_url: "https://example.com/spec".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap(),
        );
        assert!(created.contains("id: \"703\""), "{created}");
        let got = text_of(
            mcp.confluence_smart_link_get(Parameters(ConfluenceSmartLinkGetParams {
                id: "703".to_string(),
            }))
            .await
            .unwrap(),
        );
        assert!(
            got.contains("embed_url: \"https://example.com/spec\""),
            "{got}"
        );
        let del = text_of(
            mcp.confluence_smart_link_delete(Parameters(ConfluenceSmartLinkDeleteParams {
                id: "703".to_string(),
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap(),
        );
        assert!(
            del.contains("Moved Smart Link 703 (Demo) to the trash."),
            "{del}"
        );

        // Error propagation through tool_error.
        let err = mcp
            .confluence_whiteboard_create(Parameters(ConfluenceWhiteboardCreateParams {
                space_key: "ENG".to_string(),
                title: "  ".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("must not be blank"), "{err:?}");

        let err = mcp
            .confluence_database_delete(Parameters(ConfluenceDatabaseDeleteParams {
                id: "702".to_string(),
                confirm: false,
                dry_run: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("confirm: true"), "{err:?}");

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/embeds/999999"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;
        let err = mcp
            .confluence_smart_link_get(Parameters(ConfluenceSmartLinkGetParams {
                id: "999999".to_string(),
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("not found"), "{err:?}");
    }

    #[tokio::test]
    async fn delete_dry_run_of_trashed_item_says_it_would_be_refused() {
        let server = MockServer::start().await;
        mount_item(&server, TreeContentKind::Database, "702", "trashed").await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let err = content_item_delete_text(&api, TreeContentKind::Database, "702", true)
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("Deleting database 702 would be refused"),
            "{text}"
        );
        assert!(text.contains("already in the trash"), "{text}");
    }
}
