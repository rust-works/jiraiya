//! Reading a page or blog post as Confluence renders it, with its macros
//! expanded (rust-works/jiraiya#448).
//!
//! `GET /wiki/api/v2/{pages|blogposts}/{id}?body-format=export_view`. Of the
//! rendered formats `export_view` is the one whose table of contents and Jira
//! issues table are filled in by Confluence: `view` leaves both to the
//! browser.

use anyhow::{Context, Result};

use super::{ConfluenceApi, Gap};
use crate::atlassian::confluence_rendered::RenderedContent;
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluencePageResponse};

impl ConfluenceApi {
    /// Fetches page or blog post `id` as Confluence renders it, at historical
    /// `version` if one is given.
    ///
    /// # Errors
    ///
    /// Fails when the request fails, when Confluence answers with no rendered
    /// body, and, before any request, under a personal access token.
    pub async fn get_rendered_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: Option<u32>,
    ) -> Result<RenderedContent> {
        self.require_cloud(
            "Reading a rendered Confluence page or blog post",
            Gap::V1Form,
        )?;
        let version = version.map_or_else(String::new, |version| format!("&version={version}"));
        let page: ConfluencePageResponse = self
            .fetch_content(
                content_type,
                id,
                &format!("?body-format=export_view{version}"),
            )
            .await?;
        let html = page
            .body
            .and_then(|body| body.export_view)
            .map(|rendered| rendered.value)
            .with_context(|| {
                format!("Confluence returned no rendered body for {content_type} {id}")
            })?;
        let space_key = self.resolve_space_key(&page.space_id).await?;
        Ok(RenderedContent {
            content_type,
            id: page.id,
            title: page.title,
            space_key,
            status: page.status,
            version: page.version.map(|v| v.number),
            parent_id: page.parent_id,
            html,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_deployment::ConfluenceServerDcUnsupported;
    use crate::test_support::{mount_rendered, pat_client, RENDERED_MACRO_HTML};

    use ConfluenceContentType::{BlogPost, Page};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    #[tokio::test]
    async fn asks_for_the_export_view_of_either_type_at_a_version() {
        for content_type in [Page, BlogPost] {
            for version in [None, Some(2)] {
                let server = MockServer::start().await;
                mount_rendered(&server, content_type, version, RENDERED_MACRO_HTML).await;

                let content = api(&server)
                    .get_rendered_content(content_type, "12345", version)
                    .await
                    .unwrap();

                assert_eq!(
                    content,
                    RenderedContent {
                        content_type,
                        id: "12345".to_string(),
                        title: "Rendered Page".to_string(),
                        space_key: "SPACE".to_string(),
                        status: "current".to_string(),
                        version: Some(version.unwrap_or(4)),
                        parent_id: Some("100".to_string()),
                        html: RENDERED_MACRO_HTML.to_string(),
                    }
                );
                // The page or blog post and its space, and nothing the HTML
                // points at.
                let paths: Vec<String> = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|request| format!("{} {}", request.method, request.url.path()))
                    .collect();
                assert_eq!(
                    paths,
                    [
                        format!("GET /wiki/api/v2/{}/12345", content_type.collection()),
                        "GET /wiki/api/v2/spaces/98".to_string(),
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn an_answer_with_no_rendered_body_is_an_error() {
        for body in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"storage": {"value": "<p>x</p>"}}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "T",
                    "status": "current",
                    "spaceId": "98",
                    "body": body
                })))
                .mount(&server)
                .await;

            let error = api(&server)
                .get_rendered_content(Page, "12345", None)
                .await
                .unwrap_err();

            assert_eq!(
                error.to_string(),
                "Confluence returned no rendered body for page 12345"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_request_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("gone"))
            .mount(&server)
            .await;

        let error = api(&server)
            .get_rendered_content(Page, "12345", None)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("404"), "{error:#}");
    }

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_any_request() {
        let server = MockServer::start().await;

        let error = ConfluenceApi::new(pat_client(&server.uri()))
            .get_rendered_content(Page, "12345", None)
            .await
            .unwrap_err();

        assert!(
            error
                .downcast_ref::<ConfluenceServerDcUnsupported>()
                .is_some(),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
