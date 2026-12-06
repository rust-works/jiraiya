//! Confluence Cloud whiteboards, databases and Smart Links (embeds):
//! create, get (with ancestors) and trash-only delete
//! (rust-works/jiraiya#465).
//!
//! Uses Confluence Cloud REST API v2:
//! - `/wiki/api/v2/whiteboards` (`whiteboard`)
//! - `/wiki/api/v2/databases` (`database`)
//! - `/wiki/api/v2/embeds` (`embed`, called Smart Link in the Confluence UI)
//!
//! All three `DELETE` endpoints move the item to the space's trash (they never
//! purge). As with folders, jiraiya reads the item first and refuses anything
//! other than `current` so an already-trashed item is never sent a second
//! `DELETE`.

use anyhow::{bail, Context, Result};
use url::Url;

use super::{resolve_attachment_download_url, summarize_body, ConfluenceApi, Create, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    check_page_title, ConfluenceContentItem, ConfluenceContentItemResponse, NewContentItem,
    NewContentItemOptions, TreeContentKind,
};
use crate::atlassian::request_url::path_segment;

/// What a create operation is named in Cloud-only refusals.
const fn create_feature(kind: TreeContentKind) -> &'static str {
    match kind {
        TreeContentKind::Whiteboard => "Creating a Confluence whiteboard",
        TreeContentKind::Database => "Creating a Confluence database",
        TreeContentKind::SmartLink => "Creating a Confluence Smart Link",
    }
}

/// What a read operation is named in Cloud-only refusals.
const fn read_feature(kind: TreeContentKind) -> &'static str {
    match kind {
        TreeContentKind::Whiteboard => "Reading a Confluence whiteboard",
        TreeContentKind::Database => "Reading a Confluence database",
        TreeContentKind::SmartLink => "Reading a Confluence Smart Link",
    }
}

/// What a delete operation is named in Cloud-only refusals.
const fn delete_feature(kind: TreeContentKind) -> &'static str {
    match kind {
        TreeContentKind::Whiteboard => "Deleting a Confluence whiteboard",
        TreeContentKind::Database => "Deleting a Confluence database",
        TreeContentKind::SmartLink => "Deleting a Confluence Smart Link",
    }
}

/// Static parse-error context per content kind (for `parse_json` / `parse_created`).
const fn parse_error(kind: TreeContentKind) -> &'static str {
    match kind {
        TreeContentKind::Whiteboard => "Failed to parse Confluence whiteboard response",
        TreeContentKind::Database => "Failed to parse Confluence database response",
        TreeContentKind::SmartLink => "Failed to parse Confluence Smart Link response",
    }
}

/// The relative v2 path for one whiteboard, database or Smart Link:
/// `/wiki/api/v2/{collection}/{id}`.
pub fn content_item_path(kind: TreeContentKind, id: &str) -> Result<String> {
    Ok(format!(
        "{}/{}",
        kind.create_path(),
        path_segment(kind.id_label(), id)?
    ))
}

/// Validates and normalises a Smart Link target URL: must be a valid `http://`
/// or `https://` URL with a host.
fn check_embed_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Invalid Smart Link URL {raw:?}: it must not be blank. Nothing was created.");
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        anyhow::anyhow!(
            "Invalid Smart Link URL {raw:?}: expected an http:// or https:// URL. Nothing was \
             created."
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        bail!(
            "Invalid Smart Link URL {raw:?}: expected an http:// or https:// URL with a host. \
             Nothing was created."
        );
    }
    Ok(trimmed.to_string())
}

/// What a create that got no clear answer is checked by.
fn new_content_item_create(item: &NewContentItem) -> Create {
    let noun = item.kind.noun();
    let space_key = &item.space_key;
    let check = match &item.parent_id {
        Some(parent) => format!("with `confluence children {parent}` (MCP: `confluence_children`)"),
        None => format!(
            "under the space's home page with `confluence children --space {space_key} \
             --recursive --max-depth 2` (MCP: `confluence_children` with `recursive: true` and \
             `max_depth: 2`)"
        ),
    };
    Create::new(
        format!(
            "The {noun} {:?} may have been created in space {space_key}",
            item.title
        ),
        check,
    )
}

impl ConfluenceApi {
    /// `{instance}/wiki/api/v2/{collection}/{id}`, with the ID encoded as one
    /// path segment.
    fn content_item_url(&self, kind: TreeContentKind, id: &str) -> Result<String> {
        Ok(format!(
            "{}{}",
            self.client.instance_url(),
            content_item_path(kind, id)?
        ))
    }

    /// Makes every check a whiteboard, database or Smart Link create makes
    /// before sending it, and returns the request. Dry runs use it to reject
    /// the same invalid inputs.
    pub async fn check_new_content_item(
        &self,
        kind: TreeContentKind,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
        options: NewContentItemOptions,
    ) -> Result<NewContentItem> {
        self.require_cloud(create_feature(kind), Gap::CloudOnly)?;
        let noun = kind.noun();
        if title.trim().is_empty() {
            bail!("Invalid {noun} title {title:?}: it must not be blank. Nothing was created.");
        }
        check_page_title(title).context("Nothing was created")?;

        if options.private && kind == TreeContentKind::SmartLink {
            bail!("Smart Links do not support creating private items. Nothing was created.");
        }
        let template_key = match options.template_key {
            Some(_) if kind != TreeContentKind::Whiteboard => {
                bail!("Only whiteboards accept a template key. Nothing was created.");
            }
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!(
                        "Invalid whiteboard template key {raw:?}: it must not be blank. Nothing \
                         was created."
                    );
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let locale = match options.locale {
            Some(_) if kind != TreeContentKind::Whiteboard => {
                bail!("Only whiteboards accept a template locale. Nothing was created.");
            }
            Some(_) if template_key.is_none() => {
                bail!(
                    "A whiteboard template locale requires a template key (`--template` / \
                     `template_key`). Nothing was created."
                );
            }
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!(
                        "Invalid whiteboard template locale {raw:?}: it must not be blank. \
                         Nothing was created."
                    );
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let embed_url = match (kind, options.embed_url) {
            (TreeContentKind::SmartLink, Some(raw)) => Some(check_embed_url(&raw)?),
            (TreeContentKind::SmartLink, None) => {
                bail!("Creating a Smart Link requires a target URL. Nothing was created.");
            }
            (_, Some(_)) => {
                bail!("Only Smart Links accept an embed URL. Nothing was created.");
            }
            (_, None) => None,
        };

        if let Some(parent_id) = parent_id {
            path_segment("parent ID", parent_id)?;
        }
        let space = self.resolve_space(space_key).await?;
        let space_key = if space.key.is_empty() {
            space_key.to_string()
        } else {
            space.key
        };
        if let Some(parent_id) = parent_id {
            self.check_parent(noun, parent_id, &space_key, &space.id)
                .await?;
        }
        Ok(NewContentItem {
            kind,
            space_key,
            space_id: space.id,
            title: title.to_string(),
            parent_id: parent_id.map(String::from),
            private: options.private,
            template_key,
            locale,
            embed_url,
        })
    }

    /// Creates a whiteboard, database or Smart Link checked by
    /// [`Self::check_new_content_item`], and returns it as Confluence reports
    /// it.
    pub async fn create_content_item(
        &self,
        item: &NewContentItem,
    ) -> Result<ConfluenceContentItem> {
        self.require_cloud(create_feature(item.kind), Gap::CloudOnly)?;
        let noun = item.kind.noun();
        let url = format!("{}{}", self.client.instance_url(), item.path());
        let create = new_content_item_create(item);
        let response = self
            .client
            .post_json(&url, &item.body())
            .await
            .map_err(|error| {
                create.send_failed(
                    error.context(format!("Failed to send Confluence {noun} create request")),
                )
            })?;
        let status = response.status().as_u16();
        let created: ConfluenceContentItemResponse = AtlassianClient::parse_created(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| {
                    format!(
                        "Failed to create {noun} {:?} in space {}",
                        item.title, item.space_key
                    )
                })
                .map_err(|error| create.answered(status, error))?,
            parse_error(item.kind),
            &create,
        )
        .await?;
        let mut created = self.content_item_from(item.kind, created);
        created.space_key = Some(item.space_key.clone());
        Ok(created)
    }

    /// Reads a whiteboard, database or Smart Link: its metadata, space key,
    /// parent and (when `current`) ancestors.
    pub async fn get_content_item(
        &self,
        kind: TreeContentKind,
        id: &str,
    ) -> Result<ConfluenceContentItem> {
        self.require_cloud(read_feature(kind), Gap::CloudOnly)?;
        let mut item = self.read_content_item(kind, id).await?;
        if !item.space_id.is_empty() {
            item.space_key = Some(self.resolve_space_key(&item.space_id).await?);
        }
        if item.status == "current" {
            item.ancestors = self.get_container_ancestors(kind.collection(), id).await?;
        }
        Ok(item)
    }

    /// Reads a whiteboard, database or Smart Link without its space key or
    /// ancestors.
    async fn read_content_item(
        &self,
        kind: TreeContentKind,
        id: &str,
    ) -> Result<ConfluenceContentItem> {
        let noun = kind.noun();
        let url = self.content_item_url(kind, id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {noun}"))?;
        if response.status().as_u16() == 404 {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "{} {id} not found, or you may not view it (HTTP 404). Make sure the ID is a \
                 {noun}'s: `confluence children` (MCP: `confluence_children`) gives the type of \
                 each item. Confluence response: {}",
                kind.capitalized(),
                summarize_body(&body)
            );
        }
        let parsed: ConfluenceContentItemResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            parse_error(kind),
        )
        .await?;
        Ok(self.content_item_from(kind, parsed))
    }

    /// Converts a raw v2 response into [`ConfluenceContentItem`].
    fn content_item_from(
        &self,
        kind: TreeContentKind,
        raw: ConfluenceContentItemResponse,
    ) -> ConfluenceContentItem {
        let url = raw
            .links
            .and_then(|links| links.webui)
            .map(|webui| resolve_attachment_download_url(self.client.instance_url(), &webui));
        ConfluenceContentItem {
            id: raw.id,
            content_type: raw
                .content_type
                .unwrap_or_else(|| kind.content_type().to_string()),
            title: raw.title,
            // An item whose status Confluence leaves out is not taken for a
            // current one, so it is not deleted.
            status: raw.status.unwrap_or_else(|| "unknown".to_string()),
            space_key: None,
            space_id: raw.space_id,
            parent_id: raw.parent_id,
            parent_type: raw.parent_type,
            embed_url: raw.embed_url,
            author_id: raw.author_id,
            owner_id: raw.owner_id,
            created_at: raw.created_at,
            ancestors: Vec::new(),
            url,
        }
    }

    /// Reads an item for a delete and fails unless it is `current`: only a
    /// current item is moved to the trash. A trashed one is refused because
    /// jiraiya never purges whiteboards, databases or Smart Links.
    pub async fn plan_content_item_delete(
        &self,
        kind: TreeContentKind,
        id: &str,
    ) -> Result<ConfluenceContentItem> {
        self.require_cloud(delete_feature(kind), Gap::CloudOnly)?;
        let item = self.read_content_item(kind, id).await?;
        match item.status.as_str() {
            "current" => Ok(item),
            "trashed" => bail!(
                "{} {id} ({}) is already in the trash. jiraiya does not purge {}: purge it from \
                 the space's trash in Confluence",
                kind.capitalized(),
                item.title,
                kind.plural()
            ),
            other => bail!(
                "{} {id} ({}) is {other}: only a current {} can be moved to the trash",
                kind.capitalized(),
                item.title,
                kind.noun()
            ),
        }
    }

    /// Moves a whiteboard, database or Smart Link to the trash, returning it
    /// as it was read just before. Re-checks status via
    /// [`Self::plan_content_item_delete`] before sending `DELETE`.
    pub async fn delete_content_item(
        &self,
        kind: TreeContentKind,
        id: &str,
    ) -> Result<ConfluenceContentItem> {
        self.require_cloud(delete_feature(kind), Gap::CloudOnly)?;
        let item = self.plan_content_item_delete(kind, id).await?;
        let noun = kind.noun();
        let response = self
            .client
            .delete(&self.content_item_url(kind, id)?)
            .await
            .with_context(|| format!("Failed to send Confluence {noun} delete request"))?;
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to delete {noun} {id}"))?;
        Ok(item)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_types::FolderAncestor;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    fn pat_api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::with_auth(
                &server.uri(),
                &crate::atlassian::auth::AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap(),
        )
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

    async fn mount_space_by_id(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "98765",
                "key": "ENG",
                "name": "Engineering"
            })))
            .mount(server)
            .await;
    }

    fn item_json(kind: TreeContentKind, id: &str, status: Option<&str>) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "id": id,
            "type": kind.content_type(),
            "title": "Demo",
            "spaceId": "98765",
            "parentId": "100",
            "parentType": "page",
            "authorId": "acc-1",
            "ownerId": "acc-2",
            "createdAt": "2026-12-06T00:00:00.000Z",
            "_links": {
                "webui": format!("/spaces/ENG/{}/{id}", kind.content_type())
            }
        });
        if let Some(status) = status {
            obj["status"] = serde_json::Value::String(status.to_string());
        }
        if kind == TreeContentKind::SmartLink {
            obj["embedUrl"] = serde_json::Value::String("https://example.com/spec".to_string());
        }
        obj
    }

    #[tokio::test]
    async fn create_whiteboard_sends_private_template_and_locale() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        crate::test_support::mount_parent(&server, "100", "current", 98765, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/whiteboards"))
            .and(query_param("private", "true"))
            .and(body_json(serde_json::json!({
                "spaceId": "98765",
                "title": "Architecture",
                "parentId": "100",
                "templateKey": "kanban-board",
                "locale": "en-US"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                TreeContentKind::Whiteboard,
                "701",
                Some("current"),
            )))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let new = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Architecture",
                Some("100"),
                NewContentItemOptions {
                    private: true,
                    template_key: Some(" kanban-board ".to_string()),
                    locale: Some(" en-US ".to_string()),
                    embed_url: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(new.path(), "/wiki/api/v2/whiteboards?private=true");
        let created = api.create_content_item(&new).await.unwrap();
        assert_eq!(created.id, "701");
        assert_eq!(created.content_type, "whiteboard");
        assert_eq!(created.space_key.as_deref(), Some("ENG"));
        assert_eq!(created.author_id.as_deref(), Some("acc-1"));
        assert_eq!(created.owner_id.as_deref(), Some("acc-2"));
        assert_eq!(
            created.url.as_deref(),
            Some(format!("{}/wiki/spaces/ENG/whiteboard/701", server.uri()).as_str())
        );
    }

    #[tokio::test]
    async fn create_database_sends_body_and_optional_private() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/databases"))
            .and(body_json(serde_json::json!({
                "spaceId": "98765",
                "title": "Roadmap"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                TreeContentKind::Database,
                "702",
                Some("current"),
            )))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let new = api
            .check_new_content_item(
                TreeContentKind::Database,
                "ENG",
                "Roadmap",
                None,
                NewContentItemOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(new.path(), "/wiki/api/v2/databases");
        let created = api.create_content_item(&new).await.unwrap();
        assert_eq!(created.id, "702");
        assert_eq!(created.content_type, "database");
    }

    #[tokio::test]
    async fn create_smart_link_sends_embed_url() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/embeds"))
            .and(body_json(serde_json::json!({
                "spaceId": "98765",
                "title": "Spec",
                "embedUrl": "https://example.com/spec"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                TreeContentKind::SmartLink,
                "703",
                Some("current"),
            )))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let new = api
            .check_new_content_item(
                TreeContentKind::SmartLink,
                "ENG",
                "Spec",
                None,
                NewContentItemOptions {
                    embed_url: Some(" https://example.com/spec ".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(new.path(), "/wiki/api/v2/embeds");
        let created = api.create_content_item(&new).await.unwrap();
        assert_eq!(created.id, "703");
        assert_eq!(created.content_type, "embed");
        assert_eq!(
            created.embed_url.as_deref(),
            Some("https://example.com/spec")
        );
    }

    #[tokio::test]
    async fn create_validation_refuses_bad_inputs_before_any_request() {
        let server = MockServer::start().await;
        let api = api(&server);

        // Blank title.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "   ",
                None,
                NewContentItemOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be blank"), "{err}");

        // Overlong title (>255 UTF-16 code units).
        let err = api
            .check_new_content_item(
                TreeContentKind::Database,
                "ENG",
                &"a".repeat(256),
                None,
                NewContentItemOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("too long"), "{err:#}");

        // Smart Link cannot be private.
        let err = api
            .check_new_content_item(
                TreeContentKind::SmartLink,
                "ENG",
                "Spec",
                None,
                NewContentItemOptions {
                    private: true,
                    embed_url: Some("https://example.com".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");

        // Template key on non-whiteboard.
        let err = api
            .check_new_content_item(
                TreeContentKind::Database,
                "ENG",
                "Roadmap",
                None,
                NewContentItemOptions {
                    template_key: Some("kanban-board".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Only whiteboards"), "{err}");

        // Blank template key.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Board",
                None,
                NewContentItemOptions {
                    template_key: Some("   ".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be blank"), "{err}");

        // Locale on non-whiteboard.
        let err = api
            .check_new_content_item(
                TreeContentKind::Database,
                "ENG",
                "Roadmap",
                None,
                NewContentItemOptions {
                    locale: Some("en-US".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Only whiteboards"), "{err}");

        // Locale without template key.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Board",
                None,
                NewContentItemOptions {
                    locale: Some("en-US".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("requires a template key"), "{err}");

        // Blank locale.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Board",
                None,
                NewContentItemOptions {
                    template_key: Some("kanban-board".to_string()),
                    locale: Some("  ".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be blank"), "{err}");

        // Missing or bad embed URL on Smart Link.
        for embed_url in [
            None,
            Some(""),
            Some("not-a-url"),
            Some("ftp://example.com/a"),
            Some("javascript:alert(1)"),
        ] {
            let err = api
                .check_new_content_item(
                    TreeContentKind::SmartLink,
                    "ENG",
                    "Spec",
                    None,
                    NewContentItemOptions {
                        embed_url: embed_url.map(String::from),
                        ..NewContentItemOptions::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("URL"),
                "embed_url={embed_url:?}: {err}"
            );
        }

        // Embed URL on non-Smart-Link.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Board",
                None,
                NewContentItemOptions {
                    embed_url: Some("https://example.com".to_string()),
                    ..NewContentItemOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Only Smart Links"), "{err}");

        // Invalid parent ID path segment.
        let err = api
            .check_new_content_item(
                TreeContentKind::Whiteboard,
                "ENG",
                "Board",
                Some("12/34"),
                NewContentItemOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("parent ID"), "{err}");

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_falls_back_to_typed_space_key_when_response_omits_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "eng"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "98765", "key": "", "name": "Engineering"}]
            })))
            .mount(&server)
            .await;

        let new = api(&server)
            .check_new_content_item(
                TreeContentKind::Database,
                "eng",
                "Roadmap",
                None,
                NewContentItemOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(new.space_key, "eng");
    }

    #[tokio::test]
    async fn create_reports_ambiguity_on_500_or_bad_json_or_transport_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/whiteboards"))
            .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
            .mount(&server)
            .await;

        let new_with_parent = NewContentItem {
            kind: TreeContentKind::Whiteboard,
            space_key: "ENG".to_string(),
            space_id: "98765".to_string(),
            title: "Board".to_string(),
            parent_id: Some("100".to_string()),
            private: false,
            template_key: None,
            locale: None,
            embed_url: None,
        };
        let err = api(&server)
            .create_content_item(&new_with_parent)
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("may have been created"), "{text}");
        assert!(text.contains("confluence children 100"), "{text}");

        // Bad JSON after 200.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/databases"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server2)
            .await;
        let new_root = NewContentItem {
            kind: TreeContentKind::Database,
            space_key: "ENG".to_string(),
            space_id: "98765".to_string(),
            title: "DB".to_string(),
            parent_id: None,
            private: false,
            template_key: None,
            locale: None,
            embed_url: None,
        };
        let err = api(&server2)
            .create_content_item(&new_root)
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("may have been created"), "{text}");
        assert!(text.contains("--space ENG"), "{text}");

        // Transport failure before connecting (connection refused) reports the
        // send failure without falsely claiming creation.
        let dead = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap(),
        );
        let err = dead.create_content_item(&new_root).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("Failed to send Confluence database create request"),
            "{text}"
        );
        assert!(!text.contains("may have been created"), "{text}");
    }

    #[tokio::test]
    async fn get_reads_item_space_key_and_ancestors_for_each_kind() {
        for kind in [
            TreeContentKind::Whiteboard,
            TreeContentKind::Database,
            TreeContentKind::SmartLink,
        ] {
            let server = MockServer::start().await;
            mount_space_by_id(&server).await;
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/{}/701", kind.collection())))
                .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                    kind,
                    "701",
                    Some("current"),
                )))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!(
                    "/wiki/api/v2/{}/701/ancestors",
                    kind.collection()
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "10", "type": "page"},
                        {"id": "100", "type": "folder"}
                    ]
                })))
                .mount(&server)
                .await;

            let item = api(&server).get_content_item(kind, "701").await.unwrap();
            assert_eq!(item.id, "701");
            assert_eq!(item.content_type, kind.content_type());
            assert_eq!(item.status, "current");
            assert_eq!(item.space_key.as_deref(), Some("ENG"));
            assert_eq!(item.parent().as_deref(), Some("page 100"));
            assert_eq!(
                item.ancestors,
                vec![
                    FolderAncestor {
                        id: "10".to_string(),
                        content_type: "page".to_string(),
                    },
                    FolderAncestor {
                        id: "100".to_string(),
                        content_type: "folder".to_string(),
                    },
                ]
            );
        }
    }

    #[tokio::test]
    async fn get_skips_ancestors_for_trashed_item_and_skips_blank_space_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/whiteboards/701"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "701",
                "title": "Old",
                "status": "trashed",
                "spaceId": ""
            })))
            .mount(&server)
            .await;

        let item = api(&server)
            .get_content_item(TreeContentKind::Whiteboard, "701")
            .await
            .unwrap();
        assert_eq!(item.status, "trashed");
        assert_eq!(item.content_type, "whiteboard");
        assert_eq!(item.space_key, None);
        assert!(item.ancestors.is_empty());
        assert_eq!(item.children_destination(), "the top level of the space");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_parses_epoch_millisecond_created_at_as_rfc3339() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/whiteboards/701"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "701",
                "type": "whiteboard",
                "title": "LiveShape",
                "status": "trashed",
                "spaceId": "",
                "createdAt": 1_700_000_000_123_i64
            })))
            .mount(&server)
            .await;

        let item = api(&server)
            .get_content_item(TreeContentKind::Whiteboard, "701")
            .await
            .unwrap();
        assert_eq!(item.created_at.as_deref(), Some("2023-11-14T22:13:20.123Z"));
    }

    #[tokio::test]
    async fn get_reports_404_with_helpful_message() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/embeds/999"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let err = api(&server)
            .get_content_item(TreeContentKind::SmartLink, "999")
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("Smart Link 999 not found"), "{text}");
        assert!(text.contains("confluence children"), "{text}");
    }

    #[tokio::test]
    async fn delete_moves_current_item_to_trash_for_each_kind() {
        for kind in [
            TreeContentKind::Whiteboard,
            TreeContentKind::Database,
            TreeContentKind::SmartLink,
        ] {
            let server = MockServer::start().await;
            let item_path = format!("/wiki/api/v2/{}/701", kind.collection());
            Mock::given(method("GET"))
                .and(path(&item_path))
                .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                    kind,
                    "701",
                    Some("current"),
                )))
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(path(&item_path))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let deleted = api(&server).delete_content_item(kind, "701").await.unwrap();
            assert_eq!(deleted.id, "701");
            assert_eq!(deleted.children_destination(), "page 100");
        }
    }

    #[tokio::test]
    async fn delete_refuses_trashed_archived_and_unknown_status_with_no_delete_sent() {
        for (status, expected) in [
            (Some("trashed"), "already in the trash"),
            (Some("archived"), "is archived: only a current database"),
            (None, "is unknown: only a current database"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/databases/701"))
                .respond_with(ResponseTemplate::new(200).set_body_json(item_json(
                    TreeContentKind::Database,
                    "701",
                    status,
                )))
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(path("/wiki/api/v2/databases/701"))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;

            let err = api(&server)
                .delete_content_item(TreeContentKind::Database, "701")
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn server_dc_pat_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let api = pat_api(&server);

        for kind in [
            TreeContentKind::Whiteboard,
            TreeContentKind::Database,
            TreeContentKind::SmartLink,
        ] {
            let err = api
                .check_new_content_item(
                    kind,
                    "ENG",
                    "Title",
                    None,
                    NewContentItemOptions::default(),
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Confluence Cloud"), "{err}");

            let dummy = NewContentItem {
                kind,
                space_key: "ENG".to_string(),
                space_id: "1".to_string(),
                title: "Title".to_string(),
                parent_id: None,
                private: false,
                template_key: None,
                locale: None,
                embed_url: None,
            };
            let err = api.create_content_item(&dummy).await.unwrap_err();
            assert!(err.to_string().contains("Confluence Cloud"), "{err}");

            let err = api.get_content_item(kind, "1").await.unwrap_err();
            assert!(err.to_string().contains("Confluence Cloud"), "{err}");

            let err = api.plan_content_item_delete(kind, "1").await.unwrap_err();
            assert!(err.to_string().contains("Confluence Cloud"), "{err}");

            let err = api.delete_content_item(kind, "1").await.unwrap_err();
            assert!(err.to_string().contains("Confluence Cloud"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn parent_without_type_formats_id_alone() {
        let item = ConfluenceContentItem {
            id: "1".to_string(),
            content_type: "whiteboard".to_string(),
            title: "T".to_string(),
            status: "current".to_string(),
            space_key: None,
            space_id: "2".to_string(),
            parent_id: Some("99".to_string()),
            parent_type: None,
            embed_url: None,
            author_id: None,
            owner_id: None,
            created_at: None,
            ancestors: Vec::new(),
            url: None,
        };
        assert_eq!(item.parent().as_deref(), Some("99"));
        assert_eq!(item.children_destination(), "99");
        assert_eq!(TreeContentKind::Whiteboard.cli_name(), "whiteboard");
        assert_eq!(TreeContentKind::Database.cli_name(), "database");
        assert_eq!(TreeContentKind::SmartLink.cli_name(), "smart-link");
        assert_eq!(
            TreeContentKind::Whiteboard.mcp_prefix(),
            "confluence_whiteboard"
        );
        assert_eq!(
            TreeContentKind::Database.mcp_prefix(),
            "confluence_database"
        );
        assert_eq!(
            TreeContentKind::SmartLink.mcp_prefix(),
            "confluence_smart_link"
        );
    }
}
