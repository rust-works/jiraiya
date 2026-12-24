//! JIRA Cloud REST API v3 implementation of [`AtlassianApi`].

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, Result};

use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::section_view::JiraSectionTarget;

/// JIRA Cloud REST API v3 backend.
pub struct JiraApi {
    client: AtlassianClient,
}

impl JiraApi {
    /// Creates a new JIRA API backend.
    pub fn new(client: AtlassianClient) -> Self {
        Self { client }
    }

    /// The client this API sends its requests with.
    pub(crate) fn client(&self) -> &AtlassianClient {
        &self.client
    }

    /// Returns the underlying HTTP client's instance URL.
    pub fn instance_url(&self) -> &str {
        self.client.instance_url()
    }
}

impl AtlassianApi for JiraApi {
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
        Box::pin(async move {
            let issue = self.client.get_issue(id).await?;
            Ok(ContentItem {
                id: issue.key,
                title: issue.summary,
                body_adf: issue.description_adf,
                metadata: ContentMetadata::Jira {
                    status: issue.status,
                    issue_type: issue.issue_type,
                    assignee: issue.assignee,
                    assignee_account_id: issue.assignee_account_id,
                    reporter: issue.reporter,
                    reporter_account_id: issue.reporter_account_id,
                    priority: issue.priority,
                    labels: issue.labels,
                    parent: issue.parent,
                },
            })
        })
    }

    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        title: Option<&'a str>,
        _base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>> {
        Box::pin(async move {
            self.client
                .update_issue(id, body_adf, title)
                .await
                .context("Failed to update JIRA issue")?;
            Ok(UpdateOutcome::Unreported)
        })
    }

    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let user = self.client.get_myself().await?;
            Ok(user.display_name)
        })
    }

    fn backend_name(&self) -> &'static str {
        "jira"
    }
}

/// Builds a Jira [`ContentItem`] with empty issue-level metadata, for a
/// rich-text field or comment whose section read or patch needs only the issue
/// key and ADF body.
pub(crate) fn jira_content_item(
    issue_key: String,
    body_adf: Option<serde_json::Value>,
) -> ContentItem {
    ContentItem {
        id: issue_key,
        title: String::new(),
        body_adf,
        metadata: ContentMetadata::Jira {
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            parent: None,
        },
    }
}

/// JIRA Cloud REST API v3 backend for a single rich-text field on an issue.
pub struct JiraFieldApi {
    client: AtlassianClient,
    field_id: String,
    field_name: String,
}

impl JiraFieldApi {
    /// Creates a new backend targeting `field_id` (`field_name`) on an issue.
    pub fn new(client: AtlassianClient, field_id: String, field_name: String) -> Self {
        Self {
            client,
            field_id,
            field_name,
        }
    }

    /// The client this API sends its requests with.
    pub(crate) fn client(&self) -> &AtlassianClient {
        &self.client
    }
}

impl AtlassianApi for JiraFieldApi {
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
        Box::pin(async move {
            let (canonical_key, value) = self
                .client
                .get_issue_field_value(id, &self.field_id)
                .await?;
            Ok(jira_content_item(canonical_key, value))
        })
    }

    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        _title: Option<&'a str>,
        _base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>> {
        Box::pin(async move {
            let payload =
                serde_json::to_value(body_adf).context("Failed to serialize ADF document")?;
            let fields = BTreeMap::from([(self.field_id.clone(), payload)]);
            self.client
                .update_issue_with_custom_fields(id, None, None, &fields)
                .await
                .with_context(|| {
                    format!(
                        "Failed to update field '{}' ({}) on {id}",
                        self.field_name, self.field_id
                    )
                })?;
            Ok(UpdateOutcome::Unreported)
        })
    }

    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move { Ok(self.client.get_myself().await?.display_name) })
    }

    fn backend_name(&self) -> &'static str {
        "jira"
    }

    fn jira_target(&self) -> JiraSectionTarget {
        JiraSectionTarget::Field {
            id: self.field_id.clone(),
            name: Some(self.field_name.clone()),
        }
    }
}

/// JIRA Cloud REST API v3 backend for a single comment on an issue.
pub struct JiraCommentApi {
    client: AtlassianClient,
    comment_id: String,
}

impl JiraCommentApi {
    /// Creates a new backend targeting comment `comment_id` on an issue.
    pub fn new(client: AtlassianClient, comment_id: String) -> Self {
        Self { client, comment_id }
    }

    /// The client this API sends its requests with.
    pub(crate) fn client(&self) -> &AtlassianClient {
        &self.client
    }
}

impl AtlassianApi for JiraCommentApi {
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
        Box::pin(async move {
            let comment = self.client.get_comment(id, &self.comment_id).await?;
            Ok(jira_content_item(id.to_string(), comment.body_adf))
        })
    }

    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        _title: Option<&'a str>,
        _base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>> {
        Box::pin(async move {
            self.client
                .update_comment(id, &self.comment_id, body_adf, None)
                .await
                .with_context(|| format!("Failed to update comment {} on {id}", self.comment_id))?;
            Ok(UpdateOutcome::Unreported)
        })
    }

    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move { Ok(self.client.get_myself().await?.display_name) })
    }

    fn backend_name(&self) -> &'static str {
        "jira"
    }

    fn jira_target(&self) -> JiraSectionTarget {
        JiraSectionTarget::Comment {
            comment_id: self.comment_id.clone(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn jira_api_backend_name() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let api = JiraApi::new(client);
        assert_eq!(api.backend_name(), "jira");
    }

    #[tokio::test]
    async fn an_issue_has_no_inline_comments() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let api = JiraApi::new(client);
        assert!(api.get_inline_comments("PROJ-1").await.unwrap().is_empty());
    }

    #[test]
    fn jira_api_instance_url() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let api = JiraApi::new(client);
        assert_eq!(api.instance_url(), "https://org.atlassian.net");
    }

    /// Helper: stand up a wiremock server with a JIRA issue endpoint.
    async fn setup_jira_mock() -> (wiremock::MockServer, JiraApi) {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-42",
                "fields": {
                    "summary": "Fix the bug",
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Details"}]}]
                    },
                    "status": {"name": "Open"},
                    "issuetype": {"name": "Bug"},
                    "assignee": {
                        "displayName": "Alice",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000a"
                    },
                    "reporter": {
                        "displayName": "Bob",
                        "accountId": "123456:00000000-0000-0000-0000-00000000000b"
                    },
                    "priority": {"name": "High"},
                    "labels": ["backend"],
                    "parent": {"id": "10040", "key": "PROJ-40", "fields": {"summary": "Epic"}}
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = JiraApi::new(client);

        (server, api)
    }

    #[tokio::test]
    async fn get_content_success() {
        use crate::atlassian::api::{AtlassianApi, ContentMetadata};

        let (_server, api) = setup_jira_mock().await;
        let item = api.get_content("PROJ-42").await.unwrap();

        assert_eq!(item.id, "PROJ-42");
        assert_eq!(item.title, "Fix the bug");
        assert!(item.body_adf.is_some());
        match &item.metadata {
            ContentMetadata::Jira {
                status,
                issue_type,
                assignee,
                assignee_account_id,
                reporter,
                reporter_account_id,
                priority,
                labels,
                parent,
            } => {
                assert_eq!(status.as_deref(), Some("Open"));
                assert_eq!(issue_type.as_deref(), Some("Bug"));
                assert_eq!(assignee.as_deref(), Some("Alice"));
                assert_eq!(
                    assignee_account_id.as_deref(),
                    Some("123456:00000000-0000-0000-0000-00000000000a")
                );
                assert_eq!(reporter.as_deref(), Some("Bob"));
                assert_eq!(
                    reporter_account_id.as_deref(),
                    Some("123456:00000000-0000-0000-0000-00000000000b")
                );
                assert_eq!(priority.as_deref(), Some("High"));
                assert_eq!(labels, &["backend"]);
                assert_eq!(parent.as_deref(), Some("PROJ-40"));
            }
            ContentMetadata::Confluence { .. } => panic!("Expected Jira metadata"),
        }
    }

    #[tokio::test]
    async fn update_content_success() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_jira_mock().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let adf = crate::atlassian::adf_validated::ValidatedAdfDocument::empty();
        let result = api
            .update_content("PROJ-42", &adf, Some("New Title"), None)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn verify_auth_success() {
        use crate::atlassian::api::AtlassianApi;

        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayName": "Bob",
                    "accountId": "xyz789"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = JiraApi::new(client);
        let name = api.verify_auth().await.unwrap();
        assert_eq!(name, "Bob");
    }

    #[tokio::test]
    async fn jira_field_and_comment_apis_read_and_update_their_targets() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayName": "Bob",
                    "accountId": "xyz789"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-42",
                "fields": {
                    "customfield_10088": {
                        "version": 1,
                        "type": "doc",
                        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "AC"}]}]
                    }
                }
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-42/comment/10010"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "author": {"displayName": "Alice"},
                "created": "2026-01-01T00:00:00.000+0000",
                "body": {
                    "version": 1,
                    "type": "doc",
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Note"}]}]
                }
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-42/comment/10010",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10010",
                    "author": {"displayName": "Alice"},
                    "created": "2026-01-01T00:00:00.000+0000",
                    "body": {"version": 1, "type": "doc", "content": []}
                })),
            )
            .mount(&server)
            .await;

        let client = || AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let field_api = JiraFieldApi::new(
            client(),
            "customfield_10088".to_string(),
            "Acceptance Criteria".to_string(),
        );
        assert_eq!(field_api.backend_name(), "jira");
        assert_eq!(
            field_api.jira_target(),
            JiraSectionTarget::Field {
                id: "customfield_10088".to_string(),
                name: Some("Acceptance Criteria".to_string()),
            }
        );
        assert_eq!(field_api.verify_auth().await.unwrap(), "Bob");
        let item = field_api.get_content("PROJ-42").await.unwrap();
        assert_eq!(item.id, "PROJ-42");
        assert!(item.body_adf.is_some());
        let adf = crate::atlassian::adf_validated::ValidatedAdfDocument::empty();
        assert_eq!(
            field_api
                .update_content("PROJ-42", &adf, None, None)
                .await
                .unwrap(),
            UpdateOutcome::Unreported
        );

        let comment_api = JiraCommentApi::new(client(), "10010".to_string());
        assert_eq!(comment_api.backend_name(), "jira");
        assert_eq!(
            comment_api.jira_target(),
            JiraSectionTarget::Comment {
                comment_id: "10010".to_string(),
            }
        );
        assert_eq!(comment_api.verify_auth().await.unwrap(), "Bob");
        let comment_item = comment_api.get_content("PROJ-42").await.unwrap();
        assert_eq!(comment_item.id, "PROJ-42");
        assert!(comment_item.body_adf.is_some());
        assert_eq!(
            comment_api
                .update_content("PROJ-42", &adf, None, None)
                .await
                .unwrap(),
            UpdateOutcome::Unreported
        );
    }
}
