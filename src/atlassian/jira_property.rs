//! Jira entity properties: list, get, set, and delete properties on issues,
//! projects, comments, and users (rust-works/jiraiya#453).
//!
//! Jira Cloud REST API v3 endpoints:
//!
//! - Issue: `/rest/api/3/issue/{issueIdOrKey}/properties[/{propertyKey}]`
//! - Project: `/rest/api/3/project/{projectIdOrKey}/properties[/{propertyKey}]`
//! - Comment: `/rest/api/3/comment/{commentId}/properties[/{propertyKey}]`
//! - User: `/rest/api/3/user/properties[/{propertyKey}]?accountId={accountId}`
//!
//! Issue, project, and comment properties use `AtlassianClient::jira_api_url`.
//! User properties require an Atlassian Cloud `accountId` (or `me`, resolved
//! via [`AtlassianClient::get_myself`]) and are refused on Server/Data Center
//! via `AtlassianClient::require_jira_cloud`.

use std::fmt;

use anyhow::{bail, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::{path_segment, query_value};

/// The Jira entity that owns a property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraPropertyEntity {
    /// A Jira issue, identified by issue key or ID (e.g. `PROJ-123`).
    Issue(String),
    /// A Jira project, identified by project key or ID (e.g. `PROJ`).
    Project(String),
    /// A Jira issue comment, identified by numeric comment ID.
    Comment(String),
    /// A Jira user, identified by Atlassian account ID, or `me` for the
    /// authenticated user (Jira Cloud only).
    User(String),
}

impl JiraPropertyEntity {
    /// Short human-readable label naming the entity for CLI messages and
    /// confirmation prompts (e.g. `issue PROJ-123`).
    #[must_use]
    pub fn display_target(&self) -> String {
        match self {
            Self::Issue(id) => format!("issue {id}"),
            Self::Project(id) => format!("project {id}"),
            Self::Comment(id) => format!("comment {id}"),
            Self::User(id) => format!("user {id}"),
        }
    }
}

impl fmt::Display for JiraPropertyEntity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_target())
    }
}

/// One entry in a Jira entity property key listing (`GET .../properties`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraPropertyKey {
    /// The property key.
    pub key: String,
    /// The REST API URL for this property, if returned by Jira.
    #[serde(rename = "self", default, skip_serializing_if = "Option::is_none")]
    pub self_url: Option<String>,
}

/// Response wrapper for `GET .../properties`.
#[derive(Debug, Deserialize)]
struct PropertyKeysResponse {
    #[serde(default)]
    keys: Vec<JiraPropertyKey>,
}

/// A single Jira entity property (`GET .../properties/{propertyKey}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraEntityProperty {
    /// The property key.
    pub key: String,
    /// The property's JSON value.
    pub value: serde_json::Value,
}

/// Whether `PUT .../properties/{propertyKey}` created a new property or
/// updated an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraPropertyWriteOutcome {
    /// Jira returned `201 Created`.
    Created,
    /// Jira returned `200 OK` (or another 2xx status).
    Updated,
}

impl JiraPropertyWriteOutcome {
    /// Past-tense verb for CLI confirmation output.
    #[must_use]
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Updated => "Updated",
        }
    }
}

impl AtlassianClient {
    /// Builds the full Jira REST URL for `entity` and optional `property_key`,
    /// resolving `User("me")` via [`Self::get_myself`] when needed.
    async fn jira_property_url(
        &self,
        entity: &JiraPropertyEntity,
        property_key: Option<&str>,
    ) -> Result<String> {
        let encoded_key = match property_key {
            Some(key) => Some(path_segment("property key", key)?),
            None => None,
        };
        let path = match entity {
            JiraPropertyEntity::Issue(id) => {
                let id = path_segment("issue key or ID", id)?;
                match encoded_key {
                    Some(key) => format!("issue/{id}/properties/{key}"),
                    None => format!("issue/{id}/properties"),
                }
            }
            JiraPropertyEntity::Project(id) => {
                let id = path_segment("project key or ID", id)?;
                match encoded_key {
                    Some(key) => format!("project/{id}/properties/{key}"),
                    None => format!("project/{id}/properties"),
                }
            }
            JiraPropertyEntity::Comment(id) => {
                let id = path_segment("comment ID", id)?;
                match encoded_key {
                    Some(key) => format!("comment/{id}/properties/{key}"),
                    None => format!("comment/{id}/properties"),
                }
            }
            JiraPropertyEntity::User(user) => {
                self.require_jira_cloud("User entity properties", ServerDcGap::AccountIds)?;
                let account_id = self.resolve_property_user(user).await?;
                let query = query_value(&account_id);
                match encoded_key {
                    Some(key) => format!("user/properties/{key}?accountId={query}"),
                    None => format!("user/properties?accountId={query}"),
                }
            }
        };
        Ok(self.jira_api_url(&path))
    }

    /// Resolves a user identifier for user entity properties: `me` (any case)
    /// becomes the authenticated user's `accountId`; any other non-blank string
    /// is used as written.
    async fn resolve_property_user(&self, user: &str) -> Result<String> {
        let trimmed = user.trim();
        if trimmed.is_empty() {
            bail!("Invalid user account ID: it must not be empty");
        }
        if trimmed.eq_ignore_ascii_case("me") {
            let me = self.get_myself().await?;
            if me.account_id.is_empty() {
                bail!("JIRA /myself response did not include an accountId");
            }
            return Ok(me.account_id);
        }
        Ok(trimmed.to_string())
    }

    /// Returns the relative REST API path (e.g. `/rest/api/3/issue/PROJ-1/properties/foo`)
    /// that a property call for `entity` and `property_key` would target,
    /// without performing any mutation.
    ///
    /// Resolves `User("me")` via [`Self::get_myself`] so dry-run previews show
    /// the exact path that would be sent.
    ///
    /// # Errors
    ///
    /// Fails if an identifier or property key is invalid, if `User` is used
    /// against Server/Data Center, or if resolving `me` fails.
    pub async fn resolve_jira_property_path(
        &self,
        entity: &JiraPropertyEntity,
        property_key: Option<&str>,
    ) -> Result<String> {
        let url = self.jira_property_url(entity, property_key).await?;
        Ok(self.path_of(&url))
    }

    /// Lists all property keys on `entity`.
    ///
    /// # Errors
    ///
    /// Fails if the entity identifier is invalid, if `User` is used against
    /// Server/Data Center, or if the HTTP request or JSON response fails.
    pub async fn list_jira_entity_properties(
        &self,
        entity: &JiraPropertyEntity,
    ) -> Result<Vec<JiraPropertyKey>> {
        let url = self.jira_property_url(entity, None).await?;
        let response = self.get_json(&url).await?;
        let parsed: PropertyKeysResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA entity property keys response",
        )
        .await?;
        Ok(parsed.keys)
    }

    /// Fetches the property named `property_key` on `entity`.
    ///
    /// # Errors
    ///
    /// Fails if the entity identifier or property key is invalid, if `User` is
    /// used against Server/Data Center, or if the HTTP request or JSON
    /// response fails (including `404` when the property does not exist).
    pub async fn get_jira_entity_property(
        &self,
        entity: &JiraPropertyEntity,
        property_key: &str,
    ) -> Result<JiraEntityProperty> {
        let url = self.jira_property_url(entity, Some(property_key)).await?;
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA entity property response",
        )
        .await
    }

    /// Creates or updates `property_key` on `entity` with JSON `value`.
    ///
    /// Returns [`JiraPropertyWriteOutcome::Created`] when Jira responds with
    /// `201 Created`, or [`JiraPropertyWriteOutcome::Updated`] otherwise.
    ///
    /// # Errors
    ///
    /// Fails if the entity identifier or property key is invalid, if `User` is
    /// used against Server/Data Center, or if the HTTP request fails.
    pub async fn set_jira_entity_property(
        &self,
        entity: &JiraPropertyEntity,
        property_key: &str,
        value: &serde_json::Value,
    ) -> Result<JiraPropertyWriteOutcome> {
        let url = self.jira_property_url(entity, Some(property_key)).await?;
        let response = Self::ensure_success(self.put_json(&url, value).await?).await?;
        if response.status() == StatusCode::CREATED {
            Ok(JiraPropertyWriteOutcome::Created)
        } else {
            Ok(JiraPropertyWriteOutcome::Updated)
        }
    }

    /// Deletes `property_key` from `entity`.
    ///
    /// # Errors
    ///
    /// Fails if the entity identifier or property key is invalid, if `User` is
    /// used against Server/Data Center, or if the HTTP request fails.
    pub async fn delete_jira_entity_property(
        &self,
        entity: &JiraPropertyEntity,
        property_key: &str,
    ) -> Result<()> {
        let url = self.jira_property_url(entity, Some(property_key)).await?;
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@example.com", "token").unwrap()
    }

    fn server_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base_url,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn entity_display_and_outcome_verb() {
        assert_eq!(
            JiraPropertyEntity::Issue("PROJ-1".into()).to_string(),
            "issue PROJ-1"
        );
        assert_eq!(
            JiraPropertyEntity::Project("PROJ".into()).to_string(),
            "project PROJ"
        );
        assert_eq!(
            JiraPropertyEntity::Comment("10001".into()).to_string(),
            "comment 10001"
        );
        assert_eq!(JiraPropertyEntity::User("me".into()).to_string(), "user me");
        assert_eq!(JiraPropertyWriteOutcome::Created.verb(), "Created");
        assert_eq!(JiraPropertyWriteOutcome::Updated.verb(), "Updated");
    }

    #[tokio::test]
    async fn issue_property_crud() {
        let server = MockServer::start().await;
        let client = cloud_client(&server.uri());
        let entity = JiraPropertyEntity::Issue("PROJ-1".into());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [{"key": "app.meta", "self": "https://example.test/rest/api/3/issue/PROJ-1/properties/app.meta"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let keys = client.list_jira_entity_properties(&entity).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key, "app.meta");
        assert!(keys[0].self_url.is_some());

        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/app.meta"))
            .and(body_json(serde_json::json!({"flag": true})))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;

        let outcome = client
            .set_jira_entity_property(&entity, "app.meta", &serde_json::json!({"flag": true}))
            .await
            .unwrap();
        assert_eq!(outcome, JiraPropertyWriteOutcome::Created);

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/app.meta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "app.meta",
                "value": {"flag": true}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let prop = client
            .get_jira_entity_property(&entity, "app.meta")
            .await
            .unwrap();
        assert_eq!(prop.key, "app.meta");
        assert_eq!(prop.value, serde_json::json!({"flag": true}));

        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/app.meta"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        client
            .delete_jira_entity_property(&entity, "app.meta")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn project_and_comment_properties_and_update_status() {
        let server = MockServer::start().await;
        let client = cloud_client(&server.uri());

        let project = JiraPropertyEntity::Project("PROJ".into());
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": []})))
            .expect(1)
            .mount(&server)
            .await;
        assert!(client
            .list_jira_entity_properties(&project)
            .await
            .unwrap()
            .is_empty());

        Mock::given(method("PUT"))
            .and(path("/rest/api/3/project/PROJ/properties/cfg"))
            .and(body_json(serde_json::json!(42)))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            client
                .set_jira_entity_property(&project, "cfg", &serde_json::json!(42))
                .await
                .unwrap(),
            JiraPropertyWriteOutcome::Updated
        );

        let comment = JiraPropertyEntity::Comment("10001".into());
        Mock::given(method("GET"))
            .and(path("/rest/api/3/comment/10001/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"keys": []})))
            .expect(1)
            .mount(&server)
            .await;
        assert!(client
            .list_jira_entity_properties(&comment)
            .await
            .unwrap()
            .is_empty());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/comment/10001/properties/tag"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "tag", "value": "ok"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let prop = client
            .get_jira_entity_property(&comment, "tag")
            .await
            .unwrap();
        assert_eq!(prop.value, serde_json::json!("ok"));
    }

    #[tokio::test]
    async fn user_property_resolves_me_and_uses_account_id_query() {
        let server = MockServer::start().await;
        let client = cloud_client(&server.uri());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accountId": "5b10a2844c20165700ede21g",
                "displayName": "Test User",
                "active": true
            })))
            .mount(&server)
            .await;

        let resolved = client
            .resolve_jira_property_path(&JiraPropertyEntity::User("ME".into()), Some("pref"))
            .await
            .unwrap();
        assert_eq!(
            resolved,
            "/rest/api/3/user/properties/pref?accountId=5b10a2844c20165700ede21g"
        );

        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/properties"))
            .and(query_param("accountId", "5b10a2844c20165700ede21g"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [{"key": "pref"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let keys = client
            .list_jira_entity_properties(&JiraPropertyEntity::User("me".into()))
            .await
            .unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key, "pref");

        // Explicit account ID does not call /myself.
        let explicit = client
            .resolve_jira_property_path(&JiraPropertyEntity::User("acct:123".into()), Some("a b"))
            .await
            .unwrap();
        assert_eq!(
            explicit,
            "/rest/api/3/user/properties/a%20b?accountId=acct%3A123"
        );
    }

    #[tokio::test]
    async fn user_property_errors_on_server_blank_or_missing_account_id() {
        let server = MockServer::start().await;

        // Server/DC refused before any request.
        let dc = server_client(&server.uri());
        let err = dc
            .list_jira_entity_properties(&JiraPropertyEntity::User("me".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err:#}");

        // Blank user ID refused.
        let cloud = cloud_client(&server.uri());
        let err = cloud
            .list_jira_entity_properties(&JiraPropertyEntity::User("   ".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err:#}");

        // Empty accountId from /myself refused.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accountId": "",
                "displayName": "No ID",
                "active": true
            })))
            .mount(&server)
            .await;
        let err = cloud
            .list_jira_entity_properties(&JiraPropertyEntity::User("me".into()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("accountId"), "{err:#}");
    }

    #[tokio::test]
    async fn invalid_segments_and_http_errors_fail() {
        let server = MockServer::start().await;
        let client = cloud_client(&server.uri());

        assert!(client
            .list_jira_entity_properties(&JiraPropertyEntity::Issue(String::new()))
            .await
            .is_err());
        assert!(client
            .get_jira_entity_property(&JiraPropertyEntity::Issue("PROJ-1".into()), "a/b")
            .await
            .is_err());

        // 404 from unmocked endpoints.
        assert!(client
            .get_jira_entity_property(&JiraPropertyEntity::Issue("PROJ-1".into()), "missing")
            .await
            .is_err());
        assert!(client
            .set_jira_entity_property(
                &JiraPropertyEntity::Issue("PROJ-1".into()),
                "missing",
                &serde_json::json!(1)
            )
            .await
            .is_err());
        assert!(client
            .delete_jira_entity_property(&JiraPropertyEntity::Issue("PROJ-1".into()), "missing")
            .await
            .is_err());
    }
}
