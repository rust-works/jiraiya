//! Reading a page or blog post in Confluence XHTML storage format
//! (rust-works/jiraiya#520).
//!
//! `GET /wiki/api/v2/{pages|blogposts}/{id}?body-format=storage` (with
//! `&version=N` for a historical version). The output is read-only: jiraiya
//! writes pages and blog posts as ADF, not storage format.

use anyhow::{Context, Result};

use super::{ConfluenceApi, Gap};
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluencePageResponse};

impl ConfluenceApi {
    /// Fetches page or blog post `id`'s body in Confluence XHTML storage
    /// format, at historical `version` if one is given.
    ///
    /// # Errors
    ///
    /// Fails when the request fails, when Confluence answers with no storage
    /// body, and, before any request, under a personal access token.
    pub async fn get_storage_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: Option<u32>,
    ) -> Result<String> {
        self.require_cloud(
            "Reading a Confluence page or blog post in storage format",
            Gap::V1Form,
        )?;
        let version = version.map_or_else(String::new, |version| format!("&version={version}"));
        let page: ConfluencePageResponse = self
            .fetch_content(content_type, id, &format!("?body-format=storage{version}"))
            .await?;
        page.body
            .and_then(|body| body.storage)
            .map(|storage| storage.value)
            .with_context(|| format!("Confluence returned no storage body for {content_type} {id}"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_deployment::ConfluenceServerDcUnsupported;
    use crate::test_support::pat_client;

    use ConfluenceContentType::{BlogPost, Page};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    #[tokio::test]
    async fn asks_for_the_storage_body_of_either_type_at_a_version() {
        let storage_xml = "<p>Hello <strong>world</strong></p>";
        for content_type in [Page, BlogPost] {
            for version in [None, Some(2)] {
                let server = MockServer::start().await;
                let mut mock = Mock::given(method("GET"))
                    .and(path(format!(
                        "/wiki/api/v2/{}/12345",
                        content_type.collection()
                    )))
                    .and(query_param("body-format", "storage"));
                mock = match version {
                    Some(v) => mock.and(query_param("version", v.to_string())),
                    None => mock.and(query_param_is_missing("version")),
                };
                mock.respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Storage Page",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": version.unwrap_or(4)},
                    "body": {"storage": {"representation": "storage", "value": storage_xml}}
                })))
                .expect(1)
                .mount(&server)
                .await;

                let body = api(&server)
                    .get_storage_content(content_type, "12345", version)
                    .await
                    .unwrap();

                assert_eq!(body, storage_xml);
                let paths: Vec<String> = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|request| format!("{} {}", request.method, request.url.path()))
                    .collect();
                assert_eq!(
                    paths,
                    [format!(
                        "GET /wiki/api/v2/{}/12345",
                        content_type.collection()
                    )]
                );
            }
        }
    }

    #[tokio::test]
    async fn an_answer_with_no_storage_body_is_an_error() {
        for body in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"export_view": {"value": "<p>x</p>"}}),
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
                .get_storage_content(Page, "12345", None)
                .await
                .unwrap_err();

            assert_eq!(
                error.to_string(),
                "Confluence returned no storage body for page 12345"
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
            .get_storage_content(Page, "12345", None)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("404"), "{error:#}");
    }

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_any_request() {
        let server = MockServer::start().await;

        let error = ConfluenceApi::new(pat_client(&server.uri()))
            .get_storage_content(Page, "12345", None)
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
