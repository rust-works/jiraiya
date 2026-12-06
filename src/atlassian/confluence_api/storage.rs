//! Reading a page or blog post in Confluence XHTML storage format
//! (rust-works/jiraiya#520), and converting an ADF body to storage format so
//! unchanged unresolved media references can be rebuilt on write
//! (rust-works/jiraiya#532).
//!
//! - `GET /wiki/api/v2/{pages|blogposts}/{id}?body-format=storage` (with
//!   `&version=N` for a historical version).
//! - `POST /wiki/rest/api/contentbody/convert/async/storage?contentIdContext={id}`
//!   followed by `GET /wiki/rest/api/contentbody/convert/async/{asyncId}`.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::{ConfluenceApi, Gap};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_media::strip_unknown_media_filenames;
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluencePageResponse};
use crate::atlassian::interrupt::{self, Cancelled};
use crate::atlassian::request_url::{path_segment, query_value};

/// Default interval between polls of an asynchronous body conversion task.
const DEFAULT_CONVERT_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Default maximum number of polls before giving up on an asynchronous body
/// conversion task (~30s at [`DEFAULT_CONVERT_POLL_INTERVAL`]).
const DEFAULT_CONVERT_MAX_POLLS: usize = 200;

/// Response from `POST /wiki/rest/api/contentbody/convert/async/{to}`.
#[derive(Debug, Deserialize)]
struct AsyncConvertIdResponse {
    #[serde(rename = "asyncId")]
    async_id: Option<String>,
}

/// Response from `GET /wiki/rest/api/contentbody/convert/async/{id}`.
#[derive(Debug, Deserialize)]
struct AsyncConvertBodyResponse {
    status: Option<String>,
    value: Option<String>,
    error: Option<serde_json::Value>,
}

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

    /// Converts `adf` to Confluence XHTML storage format in the context of
    /// content `content_id`, stripping `__fileName` from `id=UNKNOWN_MEDIA_ID`
    /// media nodes first so unresolved slots emit `UNKNOWN_ATTACHMENT`
    /// placeholders.
    pub async fn convert_adf_to_storage(
        &self,
        content_id: &str,
        adf: &AdfDocument,
    ) -> Result<String> {
        self.convert_adf_to_storage_with_timing(
            content_id,
            adf,
            DEFAULT_CONVERT_POLL_INTERVAL,
            DEFAULT_CONVERT_MAX_POLLS,
        )
        .await
    }

    /// [`Self::convert_adf_to_storage`] with caller-chosen poll interval and
    /// poll count limit.
    async fn convert_adf_to_storage_with_timing(
        &self,
        content_id: &str,
        adf: &AdfDocument,
        poll_interval: Duration,
        max_polls: usize,
    ) -> Result<String> {
        self.require_cloud(
            "Converting a Confluence body to storage format",
            Gap::RichText,
        )?;
        let stripped = strip_unknown_media_filenames(adf)?;
        let start_url = self.client.confluence_rest_url(&format!(
            "contentbody/convert/async/storage?contentIdContext={}",
            query_value(content_id)
        ));
        let payload = serde_json::json!({
            "representation": "atlas_doc_format",
            "value": stripped,
        });
        let response = self
            .client
            .post_json(&start_url, &payload)
            .await
            .context("Failed to start Confluence ADF-to-storage conversion")?;
        let started: AsyncConvertIdResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response)
                .await
                .context("Confluence refused the ADF-to-storage conversion request")?,
            "Failed to parse Confluence async conversion response",
        )
        .await?;
        let async_id = started
            .async_id
            .filter(|id| !id.trim().is_empty())
            .context("Confluence async conversion response contained no `asyncId`")?;
        self.poll_converted_storage(&async_id, poll_interval, max_polls)
            .await
    }

    /// Polls `GET /wiki/rest/api/contentbody/convert/async/{async_id}` until it
    /// finishes or fails.
    async fn poll_converted_storage(
        &self,
        async_id: &str,
        poll_interval: Duration,
        max_polls: usize,
    ) -> Result<String> {
        let poll_url = self.client.confluence_rest_url(&format!(
            "contentbody/convert/async/{}",
            path_segment("async conversion ID", async_id)?
        ));
        for attempt in 0..max_polls {
            if interrupt::requested() {
                return Err(Cancelled(
                    "Cancelled while waiting for Confluence body conversion: nothing was written"
                        .to_string(),
                )
                .into());
            }
            if attempt > 0 {
                tokio::time::sleep(poll_interval).await;
            }
            let response = self
                .client
                .get_json(&poll_url)
                .await
                .context("Failed to poll Confluence ADF-to-storage conversion")?;
            let state: AsyncConvertBodyResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response)
                    .await
                    .context("Confluence failed while polling ADF-to-storage conversion")?,
                "Failed to parse Confluence async conversion status",
            )
            .await?;
            match state
                .status
                .as_deref()
                .map(str::to_ascii_uppercase)
                .as_deref()
            {
                Some("COMPLETED") | None if state.value.is_some() => {
                    return state
                        .value
                        .context("Confluence completed body conversion without a `value`");
                }
                Some("COMPLETED") => {
                    bail!("Confluence completed body conversion without a `value`");
                }
                Some("QUEUED" | "WORKING" | "IN_PROGRESS") => {}
                Some("FAILED") => {
                    let detail = state
                        .error
                        .map_or_else(|| "unknown error".to_string(), |e| e.to_string());
                    bail!("Confluence failed to convert ADF body to storage format: {detail}");
                }
                Some(other) => {
                    bail!("Unexpected Confluence async conversion status {other:?}");
                }
                None => {
                    bail!("Confluence async conversion returned neither `status` nor `value`");
                }
            }
        }
        bail!("Timed out waiting for Confluence ADF-to-storage conversion `{async_id}`")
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

    #[tokio::test]
    async fn convert_adf_to_storage_strips_unknown_filenames_and_polls_until_completed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/contentbody/convert/async/storage"))
            .and(query_param("contentIdContext", "12345"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"asyncId": "job-42"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&polls);
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/contentbody/convert/async/job-42"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let body = match n {
                    0 => serde_json::json!({"status": "QUEUED"}),
                    1 => serde_json::json!({"status": "WORKING"}),
                    _ => serde_json::json!({
                        "status": "COMPLETED",
                        "representation": "storage",
                        "value": "<p><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></p>"
                    }),
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .expect(3)
            .mount(&server)
            .await;

        let adf: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{
                "type": "mediaInline",
                "attrs": {"id": "UNKNOWN_MEDIA_ID", "collection": "", "__fileName": "secret.txt"}
            }]}]
        }))
        .unwrap();
        let storage = api(&server)
            .convert_adf_to_storage("12345", &adf)
            .await
            .unwrap();
        assert_eq!(
            storage,
            "<p><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></p>"
        );
        let received = server.received_requests().await.unwrap();
        let posted: serde_json::Value = received[0].body_json().unwrap();
        assert_eq!(posted["representation"], "atlas_doc_format");
        assert!(!posted["value"].as_str().unwrap().contains("secret.txt"));
    }

    #[tokio::test]
    async fn convert_adf_to_storage_reports_pat_and_protocol_failures() {
        let server = MockServer::start().await;
        let pat_err = ConfluenceApi::new(pat_client(&server.uri()))
            .convert_adf_to_storage("12345", &AdfDocument::new())
            .await
            .unwrap_err();
        assert!(pat_err
            .downcast_ref::<ConfluenceServerDcUnsupported>()
            .is_some());

        // Missing asyncId.
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/contentbody/convert/async/storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&s)
            .await;
        let err = api(&s)
            .convert_adf_to_storage("12345", &AdfDocument::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no `asyncId`"), "{err}");

        // Poll statuses: COMPLETED without value, FAILED, unexpected status, empty object, timeout.
        for (poll_json, expected) in [
            (
                serde_json::json!({"status": "COMPLETED"}),
                "without a `value`",
            ),
            (
                serde_json::json!({"status": "FAILED", "error": {"message": "boom"}}),
                "boom",
            ),
            (
                serde_json::json!({"status": "MYSTERY"}),
                "Unexpected Confluence async conversion status",
            ),
            (serde_json::json!({}), "neither `status` nor `value`"),
            (
                serde_json::json!({"status": "WORKING"}),
                "Timed out waiting",
            ),
        ] {
            let s = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/contentbody/convert/async/storage"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"asyncId": "id-1"})),
                )
                .mount(&s)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/rest/api/contentbody/convert/async/id-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(poll_json))
                .mount(&s)
                .await;
            let err = api(&s)
                .convert_adf_to_storage_with_timing(
                    "12345",
                    &AdfDocument::new(),
                    Duration::from_millis(1),
                    2,
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{expected}: {err}");
        }

        // Cancelled before polling fails with `Cancelled`.
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/contentbody/convert/async/storage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"asyncId": "id-cancel"})),
            )
            .mount(&s)
            .await;
        let cancel_err = interrupt::scope(
            interrupt::test_support::cancelled(),
            api(&s).convert_adf_to_storage("12345", &AdfDocument::new()),
        )
        .await
        .unwrap_err();
        assert!(cancel_err.is::<Cancelled>(), "{cancel_err:?}");
    }
}
