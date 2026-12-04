//! The Confluence Server and Data Center forms of the attachment calls.
//!
//! An attachment is content there: v1 lists the attachments of any content at
//! `/rest/api/content/{id}/child/attachment`, reads one at
//! `/rest/api/content/{id}`, and deletes one as it deletes a page, so a delete
//! first checks that the ID names an attachment. Its media type, size and
//! comment are in `extensions`, and its download link in `_links.download`,
//! relative to the instance URL with its context path.

use anyhow::Result;
use serde::Deserialize;

use super::{cursor_offset, ensure_type, id_string, next_cursor, V1Listing, V1Ref};
use crate::atlassian::confluence_api::{page_limit, ConfluenceApi, ContentRemoval};
use crate::atlassian::confluence_types::{
    ConfluenceAttachment, ConfluenceAttachmentEntry, ConfluenceAttachmentPage,
    ConfluenceAttachmentVersion,
};
use crate::atlassian::request_url::path_segment;

/// What a v1 attachment request expands: the version and the content holding
/// it.
const EXPAND: &str = "expand=version,container";

/// The v1 type of an attachment.
const ATTACHMENT_TYPE: &str = "attachment";

/// A v1 attachment.
#[derive(Deserialize)]
pub(super) struct V1Attachment {
    #[serde(deserialize_with = "id_string")]
    id: String,
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    version: Option<V1AttachmentVersion>,
    #[serde(default)]
    container: Option<V1Ref>,
    #[serde(default)]
    extensions: Option<V1AttachmentExtensions>,
    #[serde(rename = "_links", default)]
    links: Option<V1AttachmentLinks>,
}

/// The `version` of a v1 attachment.
#[derive(Deserialize)]
struct V1AttachmentVersion {
    number: u32,
}

/// The `extensions` of a v1 attachment.
#[derive(Deserialize)]
struct V1AttachmentExtensions {
    #[serde(rename = "mediaType", default)]
    media_type: Option<String>,
    #[serde(rename = "fileSize", default)]
    file_size: Option<u64>,
    #[serde(default)]
    comment: Option<String>,
}

/// The `_links` of a v1 attachment.
#[derive(Deserialize)]
struct V1AttachmentLinks {
    #[serde(default)]
    download: Option<String>,
}

impl From<V1Attachment> for ConfluenceAttachmentEntry {
    /// The attachment as the Cloud code reads it. The content holding it is
    /// given as its page whatever its type: on Server and Data Center one
    /// listing serves every type, so the type is not needed.
    fn from(attachment: V1Attachment) -> Self {
        let (media_type, file_size, comment) =
            attachment.extensions.map_or((None, None, None), |x| {
                (x.media_type, x.file_size, x.comment)
            });
        Self {
            id: attachment.id,
            title: attachment.title,
            status: attachment.status,
            comment,
            media_type,
            file_size,
            download_link: attachment.links.and_then(|l| l.download),
            version: attachment
                .version
                .map(|v| ConfluenceAttachmentVersion { number: v.number }),
            page_id: attachment.container.map(|c| c.id),
            blog_post_id: None,
            custom_content_id: None,
            file_id: None,
        }
    }
}

impl ConfluenceApi {
    /// The v1 URL that lists the attachments of content `id`, `limit` to a
    /// response.
    fn v1_attachments_url(&self, id: &str, limit: u32) -> Result<String> {
        Ok(self.client.confluence_rest_url(&format!(
            "content/{}/child/attachment?limit={limit}&{EXPAND}",
            path_segment("content ID", id)?
        )))
    }

    /// Every attachment of content `id` on Server and Data Center:
    /// `GET /rest/api/content/{id}/child/attachment`, every response.
    pub(in crate::atlassian::confluence_api) async fn v1_attachments(
        &self,
        id: &str,
    ) -> Result<Vec<ConfluenceAttachmentEntry>> {
        let url = self.v1_attachments_url(id, page_limit(0))?;
        let attachments: Vec<V1Attachment> = self.drain_listing(url, "page attachments").await?;
        Ok(attachments.into_iter().map(Into::into).collect())
    }

    /// [`Self::list_attachments`] on Server and Data Center:
    /// `GET /rest/api/content/{id}/child/attachment`, which lists the
    /// attachments of any content. The cursor is an offset.
    pub(in crate::atlassian::confluence_api) async fn v1_list_attachments(
        &self,
        id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceAttachmentPage> {
        let start = cursor_offset(cursor)?.unwrap_or(0);
        let mut url = self.v1_attachments_url(id, page_limit(limit))?;
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }
        if limit == 0 {
            let attachments: Vec<V1Attachment> =
                self.drain_listing(url, "page attachments").await?;
            return Ok(ConfluenceAttachmentPage {
                results: attachments.into_iter().map(attachment).collect(),
                next_cursor: None,
            });
        }
        let listing: V1Listing<V1Attachment> = self.v1_listing(&url, "page attachments").await?;
        let next_cursor = next_cursor(listing.next(), start, listing.results.len());
        Ok(ConfluenceAttachmentPage {
            results: listing.results.into_iter().map(attachment).collect(),
            next_cursor,
        })
    }

    /// The attachment with ID `id` on Server and Data Center:
    /// `GET /rest/api/content/{id}`, which must be an attachment.
    pub(in crate::atlassian::confluence_api) async fn v1_attachment(
        &self,
        id: &str,
    ) -> Result<ConfluenceAttachmentEntry> {
        self.v1_attachment_with(id, "")
            .await?
            .ok_or_else(|| anyhow::anyhow!("No Confluence attachment has ID {id}"))
    }

    /// [`Self::v1_attachment`] that also finds one in the trash
    /// (`?status=any`), since a trashed attachment can be purged: what a
    /// delete's dry run and question read (rust-works/jiraiya#490), and what is
    /// read again after the answer, to hold a purge to the version, name and
    /// content it was asked about (rust-works/jiraiya#714).
    pub(in crate::atlassian::confluence_api) async fn v1_attachment_any(
        &self,
        id: &str,
    ) -> Result<ConfluenceAttachmentEntry> {
        self.v1_attachment_with(id, "&status=any")
            .await?
            .ok_or_else(|| missing_attachment(id))
    }

    /// Reads attachment `id` with `extra` appended to the query: `None` when
    /// Confluence answers 404.
    async fn v1_attachment_with(
        &self,
        id: &str,
        extra: &str,
    ) -> Result<Option<ConfluenceAttachmentEntry>> {
        let Some(found) = self
            .v1_content::<V1Attachment>(id, &format!("?{EXPAND}{extra}"))
            .await?
        else {
            return Ok(None);
        };
        ensure_attachment(id, found.content_type.as_deref())?;
        Ok(Some(found.into()))
    }

    /// [`Self::plan_attachment_removal`] on Server and Data Center. The
    /// attachment is read (`GET /rest/api/content/{id}?status=any`) and
    /// checked to be one, since v1 deletes any content by ID. The plan's
    /// `DELETE /rest/api/content/{id}` moves it to the trash, and its
    /// `DELETE ...?status=trashed` purges it from there. An attachment already
    /// in the trash needs `purge`.
    pub(in crate::atlassian::confluence_api) async fn v1_plan_attachment_removal(
        &self,
        id: &str,
        purge: bool,
    ) -> Result<ContentRemoval> {
        let Some(found) = self
            .v1_content::<super::V1Content>(id, "?status=any")
            .await?
        else {
            return Err(missing_attachment(id));
        };
        ensure_attachment(id, found.content_type.as_deref())?;
        ContentRemoval::plan_attachment(id, found.status.as_deref(), purge)
    }
}

/// The error of a delete's read of attachment `id` that Confluence answers
/// with a 404.
fn missing_attachment(id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Attachment {id} not found or insufficient permissions. Confluence returns 404 when the \
         API user cannot see the attachment."
    )
}

/// `entry` as the CLI and MCP report it.
fn attachment(entry: V1Attachment) -> ConfluenceAttachment {
    ConfluenceAttachmentEntry::from(entry).into()
}

/// Fails unless content `id`, of v1 type `found`, is an attachment.
fn ensure_attachment(id: &str, found: Option<&str>) -> Result<()> {
    ensure_type(
        id,
        found,
        ATTACHMENT_TYPE,
        "an attachment",
        "nothing was done",
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::tests::{answer, listing, pat, sent, CONTEXT};
    use crate::atlassian::confluence_types::ConfluenceContentType::BlogPost;

    /// The route of attachment listings of content `12345`.
    const LISTING: &str = "/rest/api/content/12345/child/attachment";

    /// A v1 attachment `id` called `title` on content `container`, linking
    /// to its download as `download`.
    fn v1_attachment(id: &str, title: &str, container: &str, download: &str) -> Value {
        json!({
            "id": id,
            "type": "attachment",
            "status": "current",
            "title": title,
            "version": {"number": 2, "by": {"username": "alice"}},
            "container": {"id": container, "type": "page", "title": "A page"},
            "extensions": {"mediaType": "text/plain", "fileSize": 12, "comment": "notes"},
            "_links": {"download": download, "webui": "/pages/viewpageattachments.action"}
        })
    }

    /// [`v1_attachment`] with the download link Server/Data Center give.
    fn on_page(id: &str, title: &str) -> Value {
        v1_attachment(
            id,
            title,
            "12345",
            &format!("/download/attachments/12345/{title}?version=2&api=v2"),
        )
    }

    /// Answers `GET {CONTEXT}/rest/api/content/{id}` with `body`.
    async fn content(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("{CONTEXT}/rest/api/content/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Answers every `DELETE` with 204.
    async fn deletes(server: &MockServer) {
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn attachments_are_listed_with_an_offset_cursor() {
        let server = MockServer::start().await;
        answer(
            &server,
            LISTING,
            Some("4"),
            listing(
                json!([on_page("att7", "a.txt")]),
                Some("/rest/api/content/12345/child/attachment?limit=1&start=5"),
            ),
        )
        .await;
        let page = pat(&server)
            .list_attachments("12345", Some("4"), 1)
            .await
            .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("5"));
        let a = &page.results[0];
        assert_eq!(
            (
                a.id.as_str(),
                a.title.as_str(),
                a.media_type.as_deref(),
                a.file_size,
                a.version,
                a.page_id.as_deref(),
                a.download_url.as_deref()
            ),
            (
                "att7",
                "a.txt",
                Some("text/plain"),
                Some(12),
                Some(2),
                Some("12345"),
                Some("/download/attachments/12345/a.txt?version=2&api=v2")
            )
        );
        assert_eq!(
            sent(&server).await,
            ["GET /confluence/rest/api/content/12345/child/attachment\
                 ?limit=1&expand=version,container&start=4"]
        );
    }

    #[tokio::test]
    async fn every_attachment_is_listed_with_a_limit_of_zero() {
        let server = MockServer::start().await;
        answer(
            &server,
            LISTING,
            None,
            listing(
                json!([on_page("att7", "a.txt")]),
                Some("/rest/api/content/12345/child/attachment?limit=250&start=1"),
            ),
        )
        .await;
        answer(
            &server,
            LISTING,
            Some("1"),
            listing(json!([{"id": "att8", "title": "b.txt"}]), None),
        )
        .await;
        let page = pat(&server)
            .list_attachments_of(BlogPost, "12345", None, 0)
            .await
            .unwrap();
        let ids: Vec<_> = page.results.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["att7", "att8"]);
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.results[1].media_type, None);
        assert_eq!(sent(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn an_attachment_is_downloaded_from_its_link_under_the_context_path() {
        for link in [
            "/download/attachments/12345/a.txt?version=2&api=v2",
            "/confluence/download/attachments/12345/a.txt?version=2&api=v2",
        ] {
            let server = MockServer::start().await;
            content(
                &server,
                "att7",
                v1_attachment("att7", "a.txt", "12345", link),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(format!("{CONTEXT}/download/attachments/12345/a.txt")))
                .and(query_param("version", "2"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
                .mount(&server)
                .await;
            let (attachment, bytes) = pat(&server).download_attachment("att7").await.unwrap();
            assert_eq!(
                (attachment.id.as_str(), bytes.as_slice()),
                ("att7", &b"hello"[..])
            );
            assert_eq!(
                sent(&server).await,
                [
                    "GET /confluence/rest/api/content/att7?expand=version,container",
                    "GET /confluence/download/attachments/12345/a.txt?version=2&api=v2",
                ]
            );
        }
    }

    #[tokio::test]
    async fn reading_an_attachment_refuses_other_content_and_a_missing_id() {
        let server = MockServer::start().await;
        content(
            &server,
            "12345",
            json!({"id": "12345", "type": "page", "title": "A page"}),
        )
        .await;
        let api = pat(&server);
        let error = api.get_attachment("12345").await.unwrap_err().to_string();
        assert!(error.contains("is a page, not an attachment"), "{error}");
        let error = api.get_attachment("404").await.unwrap_err().to_string();
        assert_eq!(error, "No Confluence attachment has ID 404");
        // A delete's read, before its question and after the answer, says the
        // attachment may only be out of sight.
        let error = api.attachment_delete_target("404").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Attachment 404 not found or insufficient permissions. Confluence returns 404 when \
             the API user cannot see the attachment."
        );
    }

    #[tokio::test]
    async fn an_upload_checks_the_names_over_v1_first() {
        let server = MockServer::start().await;
        answer(
            &server,
            LISTING,
            None,
            listing(json!([on_page("att7", "Notes.TXT")]), None),
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{CONTEXT}{LISTING}")))
            .and(header("X-Atlassian-Token", "no-check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [on_page("att9", "new.txt")],
                "size": 1
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.txt");
        std::fs::write(&file, b"hello").unwrap();
        let api = pat(&server);

        let error = api
            .upload_attachment("12345", &file, Some("notes.txt"), None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Attachment att7 on page 12345 is already named"),
            "{error}"
        );
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));

        server.reset().await;
        answer(&server, LISTING, None, listing(json!([]), None)).await;
        Mock::given(method("POST"))
            .and(path(format!("{CONTEXT}{LISTING}")))
            .and(header("X-Atlassian-Token", "no-check"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [on_page("att9", "new.txt")],
                "size": 1
            })))
            .mount(&server)
            .await;
        let attachment = api
            .upload_attachment("12345", &file, None, Some("first"), true)
            .await
            .unwrap();
        assert_eq!(
            (attachment.id.as_str(), attachment.page_id.as_deref()),
            ("att9", Some("12345"))
        );
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/12345/child/attachment\
                     ?limit=250&expand=version,container",
                "POST /confluence/rest/api/content/12345/child/attachment",
            ]
        );
    }

    /// An upload to a draft has not been tried on Server and Data Center, so
    /// a 404 there is reported as it came.
    #[tokio::test]
    async fn an_upload_answered_404_is_sent_once() {
        let server = MockServer::start().await;
        answer(&server, LISTING, None, listing(json!([]), None)).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.txt");
        std::fs::write(&file, b"hello").unwrap();

        let error = pat(&server)
            .upload_attachment("12345", &file, None, None, false)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("404"), "{error}");
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/12345/child/attachment\
                     ?limit=250&expand=version,container",
                "POST /confluence/rest/api/content/12345/child/attachment",
            ]
        );
    }

    #[tokio::test]
    async fn an_update_checks_the_owner_and_keeps_the_comment() {
        let server = MockServer::start().await;
        content(&server, "att7", on_page("att7", "a.txt")).await;
        answer(
            &server,
            LISTING,
            None,
            listing(
                json!([on_page("att7", "a.txt"), on_page("att8", "b.txt")]),
                None,
            ),
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{CONTEXT}{LISTING}/att7/data")))
            .and(header("X-Atlassian-Token", "no-check"))
            .and(body_string_contains("notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(on_page("att7", "a.txt")))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let api = pat(&server);

        let error = api
            .update_attachment("999", "att7", &file, None, None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("is not on page 999: it belongs to 12345"),
            "{error}"
        );

        let error = api
            .update_attachment("12345", "att7", &file, Some("B.txt"), None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("attachment att8 on page 12345 is already named"),
            "{error}"
        );

        server.reset().await;
        content(&server, "att7", on_page("att7", "a.txt")).await;
        answer(
            &server,
            LISTING,
            None,
            listing(
                json!([on_page("att7", "a.txt"), on_page("att8", "b.txt")]),
                None,
            ),
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{CONTEXT}{LISTING}/att7/data")))
            .and(header("X-Atlassian-Token", "no-check"))
            .and(body_string_contains("notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(on_page("att7", "a.txt")))
            .mount(&server)
            .await;
        let attachment = api
            .update_attachment("12345", "att7", &file, None, None, false)
            .await
            .unwrap();
        assert_eq!(attachment.version, Some(2));
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/att7?expand=version,container",
                "GET /confluence/rest/api/content/12345/child/attachment\
                     ?limit=250&expand=version,container",
                "POST /confluence/rest/api/content/12345/child/attachment/att7/data",
            ]
        );
    }

    #[tokio::test]
    async fn an_attachment_is_trashed_and_purged_by_its_status() {
        for (status, purge, deletes_sent) in [
            ("current", false, vec![""]),
            ("current", true, vec!["", "?status=trashed"]),
            ("trashed", true, vec!["?status=trashed"]),
        ] {
            let server = MockServer::start().await;
            content(
                &server,
                "att7",
                json!({"id": "att7", "type": "attachment", "status": status, "title": "a.txt"}),
            )
            .await;
            deletes(&server).await;
            pat(&server).delete_attachment("att7", purge).await.unwrap();
            let mut expected = vec!["GET /confluence/rest/api/content/att7?status=any".to_string()];
            expected.extend(
                deletes_sent
                    .iter()
                    .map(|query| format!("DELETE /confluence/rest/api/content/att7{query}")),
            );
            assert_eq!(sent(&server).await, expected, "{status} {purge}");
        }
    }

    #[tokio::test]
    async fn an_attachment_delete_refuses_before_deleting() {
        let server = MockServer::start().await;
        content(
            &server,
            "att7",
            json!({"id": "att7", "type": "attachment", "status": "trashed", "title": "a.txt"}),
        )
        .await;
        content(
            &server,
            "12345",
            json!({"id": "12345", "type": "page", "status": "current", "title": "A page"}),
        )
        .await;
        deletes(&server).await;
        let api = pat(&server);
        for (id, expected) in [
            (
                "att7",
                "Attachment att7 is already in the trash; pass --purge",
            ),
            (
                "12345",
                "Confluence content 12345 is a page, not an attachment",
            ),
            (
                "404",
                "Attachment 404 not found or insufficient permissions",
            ),
        ] {
            let error = api
                .delete_attachment(id, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));
    }
}
