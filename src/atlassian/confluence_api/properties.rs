//! Confluence Cloud content and space properties (rust-works/jiraiya#466).
//!
//! Confluence Cloud REST API v2 endpoints:
//!
//! - Page: `/wiki/api/v2/pages/{page-id}/properties[/{property-id}]`
//! - Blog post: `/wiki/api/v2/blogposts/{blogpost-id}/properties[/{property-id}]`
//! - Comment: `/wiki/api/v2/comments/{comment-id}/properties[/{property-id}]`
//! - Space: `/wiki/api/v2/spaces/{space-id}/properties[/{property-id}]`
//!
//! Properties are addressed by key at the API surface: `set` looks up the key
//! first and sends `POST` to create or `PUT .../properties/{property-id}` with
//! an incremented `version.number` to update; `delete` looks up the property
//! ID by key before sending `DELETE`.
//!
//! Confluence Server and Data Center are not supported for these operations
//! yet and are refused under a personal access token before anything is sent.

use std::fmt;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::request_url::{confluence_next_url, path_segment, query_value};

/// Default maximum number of properties returned by [`ConfluenceApi::list_properties`].
pub const DEFAULT_PROPERTY_LIST_LIMIT: usize = 50;

/// Maximum page size accepted by Confluence Cloud REST API v2 property listings.
const MAX_PROPERTY_PAGE_SIZE: usize = 250;

/// The Confluence entity that owns a property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfluencePropertyEntity {
    /// A Confluence page, identified by numeric page ID.
    Page(String),
    /// A Confluence blog post, identified by numeric blog post ID.
    Blog(String),
    /// A Confluence footer or inline comment, identified by numeric comment ID.
    Comment(String),
    /// A Confluence space, identified by space key (e.g. `ENG`) or numeric space ID.
    Space(String),
}

impl ConfluencePropertyEntity {
    /// Short human-readable label naming the entity for CLI messages and
    /// confirmation prompts (e.g. `page 12345`, `space ENG`).
    #[must_use]
    pub fn display_target(&self) -> String {
        match self {
            Self::Page(id) => format!("page {id}"),
            Self::Blog(id) => format!("blog post {id}"),
            Self::Comment(id) => format!("comment {id}"),
            Self::Space(space) => format!("space {space}"),
        }
    }
}

impl fmt::Display for ConfluencePropertyEntity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_target())
    }
}

/// Version metadata on a Confluence content or space property.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfluencePropertyVersion {
    /// Monotonically increasing version number, starting at 1.
    pub number: u64,
    /// Optional change message recorded on the version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Whether the update was marked as a minor edit.
    #[serde(rename = "minorEdit", default, skip_serializing_if = "Option::is_none")]
    pub minor_edit: Option<bool>,
    /// Atlassian account ID of the author who wrote this version.
    #[serde(rename = "authorId", default, skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// ISO-8601 timestamp of when this version was created.
    #[serde(rename = "createdAt", default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// A single Confluence content or space property.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfluenceProperty {
    /// Server-assigned property ID.
    pub id: String,
    /// User-defined property key.
    pub key: String,
    /// Arbitrary JSON value stored under `key`.
    pub value: Value,
    /// Version metadata returned by Confluence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<ConfluencePropertyVersion>,
}

impl ConfluenceProperty {
    /// Current version number, if present.
    #[must_use]
    pub fn version_number(&self) -> Option<u64> {
        self.version.as_ref().map(|v| v.number)
    }
}

/// Paginated response from [`ConfluenceApi::list_properties`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluencePropertyListPage {
    /// Properties returned in this listing.
    pub results: Vec<ConfluenceProperty>,
    /// `true` when Confluence reported additional pages beyond the requested limit.
    pub has_more: bool,
}

/// Whether setting a property created a new entry or updated an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfluencePropertyWriteOutcome {
    /// Created via `POST .../properties`.
    Created,
    /// Updated via `PUT .../properties/{property-id}`.
    Updated,
}

impl ConfluencePropertyWriteOutcome {
    /// Past-tense verb for CLI confirmation output.
    #[must_use]
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Updated => "Updated",
        }
    }
}

/// Planned write returned by [`ConfluenceApi::plan_set_property`], used for
/// `--dry-run` previews and for executing the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfluencePropertySetPlan {
    /// HTTP method (`POST` for create, `PUT` for update).
    pub method: &'static str,
    /// Relative REST API path (e.g. `/wiki/api/v2/pages/123/properties`).
    pub path: String,
    /// Exact JSON request body to send.
    pub body: Value,
    /// Whether this write will create or update the property.
    pub outcome: ConfluencePropertyWriteOutcome,
}

/// Planned delete returned by [`ConfluenceApi::plan_delete_property`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfluencePropertyDeletePlan {
    /// Relative REST API path (e.g. `/wiki/api/v2/pages/123/properties/456`).
    pub path: String,
    /// The existing property that will be deleted.
    pub property: ConfluenceProperty,
}

#[derive(Debug, Deserialize)]
struct PropertyLinks {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PropertiesResponse {
    #[serde(default)]
    results: Vec<ConfluenceProperty>,
    #[serde(rename = "_links", default)]
    links: Option<PropertyLinks>,
}

/// Rejects an empty or whitespace-only property key.
fn validate_property_key(key: &str) -> Result<&str> {
    if key.trim().is_empty() {
        bail!("Invalid property key: it must not be empty");
    }
    Ok(key)
}

impl ConfluenceApi {
    /// Builds the v2 collection URL (`/wiki/api/v2/.../properties`) for `entity`,
    /// refusing Server/Data Center clients up front and resolving space keys
    /// to numeric space IDs when needed.
    async fn resolve_property_collection_url(
        &self,
        entity: &ConfluencePropertyEntity,
    ) -> Result<String> {
        self.require_cloud("Confluence content and space properties", Gap::V1Form)?;
        let base = self.client.instance_url();
        match entity {
            ConfluencePropertyEntity::Page(id) => {
                let id = path_segment("page ID", id)?;
                Ok(format!("{base}/wiki/api/v2/pages/{id}/properties"))
            }
            ConfluencePropertyEntity::Blog(id) => {
                let id = path_segment("blog post ID", id)?;
                Ok(format!("{base}/wiki/api/v2/blogposts/{id}/properties"))
            }
            ConfluencePropertyEntity::Comment(id) => {
                let id = path_segment("comment ID", id)?;
                Ok(format!("{base}/wiki/api/v2/comments/{id}/properties"))
            }
            ConfluencePropertyEntity::Space(space) => {
                let trimmed = space.trim();
                if trimmed.is_empty() {
                    bail!("Space key or ID must not be empty");
                }
                let space_id = if trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    trimmed.to_string()
                } else {
                    self.resolve_space_id(trimmed).await?
                };
                let id = path_segment("space ID", &space_id)?;
                Ok(format!("{base}/wiki/api/v2/spaces/{id}/properties"))
            }
        }
    }

    /// Looks up a single property by exact key under an already-resolved
    /// collection URL.
    async fn find_property_by_key_at(
        &self,
        collection_url: &str,
        property_key: &str,
    ) -> Result<Option<ConfluenceProperty>> {
        let mut next_url = Some(format!(
            "{collection_url}?key={}&limit=25",
            query_value(property_key)
        ));
        while let Some(url) = next_url {
            let response = self.client.get_json(&url).await?;
            let page: PropertiesResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence properties response",
            )
            .await?;
            if let Some(found) = page.results.into_iter().find(|p| p.key == property_key) {
                return Ok(Some(found));
            }
            next_url = page
                .links
                .and_then(|links| links.next)
                .filter(|next| !next.is_empty())
                .map(|next| confluence_next_url(self.client.instance_url(), &next));
        }
        Ok(None)
    }

    /// Lists properties on `entity`, optionally filtered by `key_filter`,
    /// following cursor pagination up to `limit` entries (`0` fetches all pages).
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid entity identifiers, when a
    /// space key cannot be resolved, or if the HTTP request or JSON response fails.
    pub async fn list_properties(
        &self,
        entity: &ConfluencePropertyEntity,
        key_filter: Option<&str>,
        limit: usize,
    ) -> Result<ConfluencePropertyListPage> {
        let collection_url = self.resolve_property_collection_url(entity).await?;
        if let Some(key) = key_filter {
            validate_property_key(key)?;
        }

        let page_size = if limit == 0 {
            MAX_PROPERTY_PAGE_SIZE
        } else {
            limit.min(MAX_PROPERTY_PAGE_SIZE)
        };
        let initial_url = match key_filter {
            Some(key) => format!(
                "{collection_url}?key={}&limit={page_size}",
                query_value(key)
            ),
            None => format!("{collection_url}?limit={page_size}"),
        };

        let mut results = Vec::new();
        let mut next_url = Some(initial_url);
        let mut has_more = false;

        while let Some(url) = next_url {
            let response = self.client.get_json(&url).await?;
            let page: PropertiesResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence properties response",
            )
            .await?;
            let next_link = page
                .links
                .and_then(|links| links.next)
                .filter(|next| !next.is_empty());

            results.extend(page.results);
            if limit > 0 && results.len() >= limit {
                has_more = results.len() > limit || next_link.is_some();
                results.truncate(limit);
                break;
            }
            next_url = next_link.map(|next| confluence_next_url(self.client.instance_url(), &next));
        }

        Ok(ConfluencePropertyListPage { results, has_more })
    }

    /// Fetches a single property named `property_key` on `entity`.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid identifiers/keys, when no
    /// property with `property_key` exists on `entity`, or on HTTP/JSON failure.
    pub async fn get_property(
        &self,
        entity: &ConfluencePropertyEntity,
        property_key: &str,
    ) -> Result<ConfluenceProperty> {
        validate_property_key(property_key)?;
        let collection_url = self.resolve_property_collection_url(entity).await?;
        self.find_property_by_key_at(&collection_url, property_key)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Property \"{property_key}\" not found on {entity}"))
    }

    /// Plans a create (`POST`) or update (`PUT`) of `property_key` on `entity`
    /// without mutating anything.
    ///
    /// Reads the existing property (if any) so updates compute `version.number + 1`
    /// and target the exact `/properties/{property-id}` path.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid identifiers/keys, or if the
    /// lookup request fails.
    pub async fn plan_set_property(
        &self,
        entity: &ConfluencePropertyEntity,
        property_key: &str,
        value: &Value,
        message: Option<&str>,
    ) -> Result<ConfluencePropertySetPlan> {
        validate_property_key(property_key)?;
        let collection_url = self.resolve_property_collection_url(entity).await?;
        if let Some(existing) = self
            .find_property_by_key_at(&collection_url, property_key)
            .await?
        {
            let next_version = existing
                .version
                .as_ref()
                .map_or(1, |v| v.number)
                .saturating_add(1);
            let mut version_obj = Map::new();
            version_obj.insert("number".to_string(), json!(next_version));
            if let Some(msg) = message.map(str::trim).filter(|m| !m.is_empty()) {
                version_obj.insert("message".to_string(), json!(msg));
            }
            let prop_id = path_segment("property ID", &existing.id)?;
            let url = format!("{collection_url}/{prop_id}");
            let body = json!({
                "key": property_key,
                "value": value,
                "version": Value::Object(version_obj),
            });
            return Ok(ConfluencePropertySetPlan {
                method: "PUT",
                path: self.client.path_of(&url),
                body,
                outcome: ConfluencePropertyWriteOutcome::Updated,
            });
        }

        let body = json!({
            "key": property_key,
            "value": value,
        });
        Ok(ConfluencePropertySetPlan {
            method: "POST",
            path: self.client.path_of(&collection_url),
            body,
            outcome: ConfluencePropertyWriteOutcome::Created,
        })
    }

    /// Creates or updates `property_key` on `entity` with JSON `value`.
    ///
    /// When `property_key` already exists, increments its version number and
    /// includes `message` (if non-empty) in `version.message`.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid identifiers/keys, or if the
    /// HTTP request or response parsing fails.
    pub async fn set_property(
        &self,
        entity: &ConfluencePropertyEntity,
        property_key: &str,
        value: &Value,
        message: Option<&str>,
    ) -> Result<(ConfluenceProperty, ConfluencePropertyWriteOutcome)> {
        let plan = self
            .plan_set_property(entity, property_key, value, message)
            .await?;
        let url = format!("{}{}", self.client.instance_url(), plan.path);
        let response = match plan.outcome {
            ConfluencePropertyWriteOutcome::Created => {
                self.client.post_json(&url, &plan.body).await?
            }
            ConfluencePropertyWriteOutcome::Updated => {
                self.client.put_json(&url, &plan.body).await?
            }
        };
        let saved: ConfluenceProperty = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence property write response",
        )
        .await?;
        Ok((saved, plan.outcome))
    }

    /// Plans deleting `property_key` on `entity` by resolving its property ID
    /// and path without deleting anything.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid identifiers/keys, when the
    /// property does not exist, or if the lookup request fails.
    pub async fn plan_delete_property(
        &self,
        entity: &ConfluencePropertyEntity,
        property_key: &str,
    ) -> Result<ConfluencePropertyDeletePlan> {
        validate_property_key(property_key)?;
        let collection_url = self.resolve_property_collection_url(entity).await?;
        let existing = self
            .find_property_by_key_at(&collection_url, property_key)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Property \"{property_key}\" not found on {entity}"))?;
        let prop_id = path_segment("property ID", &existing.id)?;
        let url = format!("{collection_url}/{prop_id}");
        Ok(ConfluencePropertyDeletePlan {
            path: self.client.path_of(&url),
            property: existing,
        })
    }

    /// Deletes `property_key` on `entity`, returning the property that was deleted.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid identifiers/keys, when the
    /// property does not exist, or if the HTTP request fails.
    pub async fn delete_property(
        &self,
        entity: &ConfluencePropertyEntity,
        property_key: &str,
    ) -> Result<ConfluenceProperty> {
        let plan = self.plan_delete_property(entity, property_key).await?;
        let url = format!("{}{}", self.client.instance_url(), plan.path);
        AtlassianClient::ensure_success(self.client.delete(&url).await?).await?;
        Ok(plan.property)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud_api(base_url: &str) -> ConfluenceApi {
        let client = AtlassianClient::new(base_url, "user@example.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    fn server_dc_api(base_url: &str) -> ConfluenceApi {
        let client = AtlassianClient::with_auth(
            base_url,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        )
        .unwrap();
        ConfluenceApi::new(client)
    }

    fn sample_property(id: &str, key: &str, value: Value, version: u64) -> Value {
        json!({
            "id": id,
            "key": key,
            "value": value,
            "version": {
                "number": version,
                "minorEdit": false,
                "authorId": "acc-1",
                "createdAt": "2026-12-05T00:00:00.000Z"
            }
        })
    }

    #[test]
    fn display_target_formats_every_entity() {
        assert_eq!(
            ConfluencePropertyEntity::Page("123".into()).to_string(),
            "page 123"
        );
        assert_eq!(
            ConfluencePropertyEntity::Blog("456".into()).to_string(),
            "blog post 456"
        );
        assert_eq!(
            ConfluencePropertyEntity::Comment("789".into()).to_string(),
            "comment 789"
        );
        assert_eq!(
            ConfluencePropertyEntity::Space("ENG".into()).to_string(),
            "space ENG"
        );
    }

    #[test]
    fn outcome_verbs_and_version_number() {
        assert_eq!(ConfluencePropertyWriteOutcome::Created.verb(), "Created");
        assert_eq!(ConfluencePropertyWriteOutcome::Updated.verb(), "Updated");
        let prop = ConfluenceProperty {
            id: "1".into(),
            key: "k".into(),
            value: json!(true),
            version: None,
        };
        assert_eq!(prop.version_number(), None);
    }

    #[tokio::test]
    async fn server_dc_is_refused_before_sending_anything() {
        let server = MockServer::start().await;
        let api = server_dc_api(&server.uri());
        let entity = ConfluencePropertyEntity::Page("100".into());

        for err in [
            api.list_properties(&entity, None, 50).await.unwrap_err(),
            api.get_property(&entity, "k").await.unwrap_err(),
            api.plan_set_property(&entity, "k", &json!(1), None)
                .await
                .unwrap_err(),
            api.plan_delete_property(&entity, "k").await.unwrap_err(),
        ] {
            assert!(
                err.to_string().contains("Server/Data Center"),
                "unexpected error: {err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_blank_key_and_blank_space() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());
        assert!(api.get_property(&page, "  ").await.is_err());
        assert!(api.list_properties(&page, Some(""), 10).await.is_err());
        assert!(api
            .list_properties(&ConfluencePropertyEntity::Space("  ".into()), None, 10)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn list_properties_paginates_and_handles_zero_limit() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());

        // Bounded limit == 2 stops after 2 items and marks has_more = true.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("limit", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("1", "a", json!(1), 1)],
                "_links": { "next": "/wiki/api/v2/pages/100/properties?cursor=c2&limit=2" }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("cursor", "c2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    sample_property("2", "b", json!(2), 1),
                    sample_property("3", "c", json!(3), 1)
                ],
                "_links": {}
            })))
            .mount(&server)
            .await;

        let listed = api.list_properties(&page, None, 2).await.unwrap();
        assert_eq!(listed.results.len(), 2);
        assert_eq!(listed.results[0].key, "a");
        assert_eq!(listed.results[1].key, "b");
        assert!(listed.has_more);

        // limit == 0 drains all pages with page size 250 and has_more = false.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("limit", "250"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("1", "a", json!(1), 1)],
                "_links": { "next": "/wiki/api/v2/pages/100/properties?cursor=all2&limit=250" }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("cursor", "all2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    sample_property("2", "b", json!(2), 1),
                    sample_property("3", "c", json!(3), 1)
                ],
                "_links": {}
            })))
            .mount(&server)
            .await;

        let all = api.list_properties(&page, None, 0).await.unwrap();
        assert_eq!(all.results.len(), 3);
        assert!(!all.has_more);
    }

    #[tokio::test]
    async fn find_property_by_key_follows_pagination_and_delete_reports_missing() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());

        // First page does not contain the target key; second page does.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("key", "target"))
            .and(query_param("limit", "25"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("1", "other", json!(1), 1)],
                "_links": { "next": "/wiki/api/v2/pages/100/properties?key=target&cursor=p2" }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("cursor", "p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("2", "target", json!(true), 2)],
                "_links": {}
            })))
            .mount(&server)
            .await;

        let found = api.get_property(&page, "target").await.unwrap();
        assert_eq!(found.id, "2");

        // plan_delete_property reports not found when key is absent.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("key", "absent"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;

        let err = api.plan_delete_property(&page, "absent").await.unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn list_and_get_support_blog_comment_and_space_key_resolution() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());

        // Blog post
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/200/properties"))
            .and(query_param("key", "blog.meta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("p1", "blog.meta", json!({"tag": "news"}), 3)]
            })))
            .mount(&server)
            .await;

        let blog_prop = api
            .get_property(&ConfluencePropertyEntity::Blog("200".into()), "blog.meta")
            .await
            .unwrap();
        assert_eq!(blog_prop.id, "p1");
        assert_eq!(blog_prop.version_number(), Some(3));

        // Comment
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/comments/300/properties"))
            .and(query_param("key", "c.key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("p2", "c.key", json!("ok"), 1)]
            })))
            .mount(&server)
            .await;

        let comment_prop = api
            .get_property(&ConfluencePropertyEntity::Comment("300".into()), "c.key")
            .await
            .unwrap();
        assert_eq!(comment_prop.value, json!("ok"));

        // Space by key resolves via /wiki/api/v2/spaces?keys=ENG
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "999", "key": "ENG", "name": "Engineering", "type": "global", "status": "current"}]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(query_param("key", "sp.key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("p3", "sp.key", json!({"owner": "team"}), 2)]
            })))
            .mount(&server)
            .await;

        let space_prop = api
            .get_property(&ConfluencePropertyEntity::Space("ENG".into()), "sp.key")
            .await
            .unwrap();
        assert_eq!(space_prop.id, "p3");

        // Space by numeric ID skips space lookup
        let space_by_id = api
            .list_properties(
                &ConfluencePropertyEntity::Space("999".into()),
                Some("sp.key"),
                10,
            )
            .await
            .unwrap();
        assert_eq!(space_by_id.results.len(), 1);
    }

    #[tokio::test]
    async fn get_property_returns_not_found_when_missing() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("key", "missing"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;

        let err = api
            .get_property(&ConfluencePropertyEntity::Page("100".into()), "missing")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn set_property_creates_when_absent_and_updates_with_incremented_version() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());

        // 1. Create path (GET returns empty -> POST)
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("key", "my.prop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .up_to_n_times(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(body_json(json!({
                "key": "my.prop",
                "value": {"enabled": true}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(sample_property(
                "55",
                "my.prop",
                json!({"enabled": true}),
                1,
            )))
            .mount(&server)
            .await;

        let plan = api
            .plan_set_property(&page, "my.prop", &json!({"enabled": true}), Some("ignored"))
            .await
            .unwrap();
        assert_eq!(plan.method, "POST");
        assert_eq!(plan.path, "/wiki/api/v2/pages/100/properties");
        assert_eq!(plan.outcome, ConfluencePropertyWriteOutcome::Created);

        let (created, outcome) = api
            .set_property(&page, "my.prop", &json!({"enabled": true}), None)
            .await
            .unwrap();
        assert_eq!(outcome, ConfluencePropertyWriteOutcome::Created);
        assert_eq!(created.id, "55");
        assert_eq!(created.version_number(), Some(1));

        // 2. Update path (GET returns version 1 -> PUT with version 2 + message)
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .and(query_param("key", "my.prop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("55", "my.prop", json!({"enabled": true}), 1)]
            })))
            .mount(&server)
            .await;

        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/100/properties/55"))
            .and(body_json(json!({
                "key": "my.prop",
                "value": {"enabled": false},
                "version": {"number": 2, "message": "flip flag"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(sample_property(
                "55",
                "my.prop",
                json!({"enabled": false}),
                2,
            )))
            .mount(&server)
            .await;

        let (updated, outcome) = api
            .set_property(
                &page,
                "my.prop",
                &json!({"enabled": false}),
                Some("flip flag"),
            )
            .await
            .unwrap();
        assert_eq!(outcome, ConfluencePropertyWriteOutcome::Updated);
        assert_eq!(updated.version_number(), Some(2));
        assert_eq!(updated.value, json!({"enabled": false}));
    }

    #[tokio::test]
    async fn delete_property_resolves_id_and_sends_delete() {
        let server = MockServer::start().await;
        let api = cloud_api(&server.uri());
        let space = ConfluencePropertyEntity::Space("999".into());

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(query_param("key", "obsolete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [sample_property("77", "obsolete", json!("bye"), 4)]
            })))
            .mount(&server)
            .await;

        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/spaces/999/properties/77"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let plan = api.plan_delete_property(&space, "obsolete").await.unwrap();
        assert_eq!(plan.path, "/wiki/api/v2/spaces/999/properties/77");
        assert_eq!(plan.property.id, "77");

        let deleted = api.delete_property(&space, "obsolete").await.unwrap();
        assert_eq!(deleted.id, "77");
    }
}
