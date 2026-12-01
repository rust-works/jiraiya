//! Reads the target of a Confluence delete or removal before its dry run or
//! its confirmation prompt (rust-works/jiraiya#490), as
//! [`crate::atlassian::delete_target`] does for Jira.
//!
//! Each method names its target from what it read, or fails when it is not
//! there, before anything is changed.

use anyhow::Result;
use serde_json::Value;

use super::{is_not_found, ConfluenceApi, ResolvedRestriction};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::delete_target::{missing_target, missing_target_of};

/// The other kind of comment.
fn other_kind(kind: CommentKind) -> CommentKind {
    match kind {
        CommentKind::Footer => CommentKind::Inline,
        CommentKind::Inline => CommentKind::Footer,
    }
}

/// `a footer` or `an inline`.
fn article(kind: CommentKind) -> &'static str {
    match kind {
        CommentKind::Footer => "a footer",
        CommentKind::Inline => "an inline",
    }
}

/// ` on page 123`, ` on blog post 456`, or nothing, from the IDs a v2
/// comment or attachment gives for what holds it.
fn holder(value: &Value) -> String {
    [
        ("pageId", "page"),
        ("blogPostId", "blog post"),
        ("customContentId", "custom content"),
    ]
    .into_iter()
    .find_map(|(field, noun)| {
        value[field]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| format!(" on {noun} {id}"))
    })
    .unwrap_or_default()
}

/// An attachment as read before its delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDeleteTarget {
    /// `attachment att123 (report.pdf on page 456)`.
    pub name: String,
    /// Its status, such as `current`, or `trashed` once it is in the trash,
    /// when Confluence says.
    pub status: Option<String>,
}

impl ConfluenceApi {
    /// `GET url` as JSON, or the error a failed read gives.
    async fn read_json(&self, url: &str) -> Result<Value> {
        let response = self.client.get_json(url).await?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse the item to delete",
        )
        .await
    }

    /// Names comment `comment_id`, which the caller says is a `kind` comment:
    /// `footer comment 123 on page 456`.
    ///
    /// Cloud's v2 API serves each kind at its own endpoint and answers 404
    /// for the other kind's IDs, so a 404 is followed by a read as the other
    /// kind, and a comment of the other kind is refused as such rather than
    /// as missing. On Server and Data Center the comment's type and location
    /// are checked as the delete itself checks them.
    pub async fn comment_delete_target(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<String> {
        let target = format!("{kind} comment {comment_id}");
        if self.client.is_confluence_server_dc() {
            self.v1_check_comment(comment_id, kind).await?;
            return Ok(target);
        }
        let err = match self.read_json(&self.comment_url(comment_id, kind)?).await {
            Ok(comment) => return Ok(format!("{target}{}", holder(&comment))),
            Err(err) if is_not_found(&err) => err,
            Err(err) => return Err(err),
        };
        let other = other_kind(kind);
        match self.read_json(&self.comment_url(comment_id, other)?).await {
            Ok(_) => {}
            Err(other) if is_not_found(&other) => return Err(missing_target(err, &target)),
            Err(other) => return Err(other),
        }
        anyhow::bail!(
            "Comment {comment_id} is {} comment, not {} comment, so nothing was deleted; \
                 give its kind as {other}",
            article(other),
            article(kind)
        )
    }

    /// Names attachment `attachment_id`:
    /// `attachment att123 (report.pdf on page 456)`, and gives its status,
    /// since one in the trash can only be purged (rust-works/jiraiya#494).
    pub async fn attachment_delete_target(
        &self,
        attachment_id: &str,
    ) -> Result<AttachmentDeleteTarget> {
        let target = format!("attachment {attachment_id}");
        // Server and Data Center leave a trashed attachment out of a plain
        // read, and one in the trash can still be purged.
        let entry = if self.client.is_confluence_server_dc() {
            self.v1_attachment_any(attachment_id).await?
        } else {
            self.get_attachment_entry(attachment_id)
                .await
                .map_err(|err| missing_target(err, &target))?
        };
        let on = match entry.owner() {
            Some(("pages", id)) => format!(" on page {id}"),
            Some(("blogposts", id)) => format!(" on blog post {id}"),
            Some((_, id)) => format!(" on custom content {id}"),
            None => String::new(),
        };
        Ok(AttachmentDeleteTarget {
            name: format!("{target} ({}{on})", entry.title),
            status: entry.status,
        })
    }

    /// The names of the labels on page or blog post `id`, failing when it
    /// does not exist.
    pub async fn label_removal_target(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<Vec<String>> {
        // The removal takes any content ID, so a blog post ID given without
        // `--blog` is read as a blog post rather than refused.
        let labels = match self.get_labels_of(content_type, id).await {
            Err(err) if content_type == ConfluenceContentType::Page && is_not_found(&err) => self
                .get_labels_of(ConfluenceContentType::BlogPost, id)
                .await
                .map_err(|other| if is_not_found(&other) { err } else { other }),
            labels => labels,
        }
        .map_err(|err| missing_target_of(err, &format!("{content_type} {id}"), "removed"))?;
        Ok(labels.into_iter().map(|label| label.name).collect())
    }

    /// Whether `restriction` is in place on page `page_id`, failing when the
    /// page does not exist.
    ///
    /// `GET` of the restriction's own URL answers 200 when the user or group
    /// holds it, and 404 when it does not or when the page is missing, so a
    /// 404 is followed by a read of the page.
    pub async fn restriction_in_place(
        &self,
        page_id: &str,
        restriction: &ResolvedRestriction,
    ) -> Result<bool> {
        self.require_cloud(
            "Reading Confluence page restrictions",
            super::Gap::CloudOnly,
        )?;
        let response = self.client.get_json(&restriction.url).await?;
        match AtlassianClient::ensure_success(response).await {
            Ok(_) => Ok(true),
            Err(err) if is_not_found(&err) => {
                // Restrictions take any content ID, so a blog post's is read
                // as one before the page is called missing.
                match self
                    .get_metadata_of(ConfluenceContentType::Page, page_id)
                    .await
                {
                    Err(err) if is_not_found(&err) => self
                        .get_metadata_of(ConfluenceContentType::BlogPost, page_id)
                        .await
                        .map_err(|other| if is_not_found(&other) { err } else { other }),
                    read => read,
                }
                .map_err(|err| missing_target_of(err, &format!("page {page_id}"), "revoked"))?;
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn api(base_url: &str) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(base_url, "u@t.com", "tok").unwrap())
    }

    async fn serve(server: &MockServer, route: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_comment_is_named_with_what_holds_it() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/5",
            serde_json::json!({"id": "5", "pageId": "456"}),
        )
        .await;
        serve(
            &server,
            "/wiki/api/v2/inline-comments/6",
            serde_json::json!({"id": "6", "blogPostId": "789"}),
        )
        .await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/7",
            serde_json::json!({"id": "7"}),
        )
        .await;
        let api = api(&server.uri());
        assert_eq!(
            api.comment_delete_target("5", CommentKind::Footer)
                .await
                .unwrap(),
            "footer comment 5 on page 456"
        );
        assert_eq!(
            api.comment_delete_target("6", CommentKind::Inline)
                .await
                .unwrap(),
            "inline comment 6 on blog post 789"
        );
        assert_eq!(
            api.comment_delete_target("7", CommentKind::Footer)
                .await
                .unwrap(),
            "footer comment 7"
        );
    }

    /// rust-works/jiraiya#490 (and #496's delete): a comment of the other
    /// kind is refused as such, and one of neither kind as missing.
    #[tokio::test]
    async fn a_comment_of_the_wrong_kind_or_none_is_refused() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/inline-comments/5",
            serde_json::json!({"id": "5", "pageId": "456"}),
        )
        .await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/6",
            serde_json::json!({"id": "6", "pageId": "456"}),
        )
        .await;
        let api = api(&server.uri());
        let err = api
            .comment_delete_target("5", CommentKind::Footer)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 is an inline comment, not a footer comment, so nothing was deleted; give \
             its kind as inline"
        );
        let err = api
            .comment_delete_target("6", CommentKind::Inline)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 6 is a footer comment, not an inline comment, so nothing was deleted; give \
             its kind as footer"
        );
        let err = api
            .comment_delete_target("9", CommentKind::Footer)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Footer comment 9 does not exist, or you cannot see it, so nothing was deleted"
        );
    }

    /// Only a 404 leads to the other kind; another failure is reported as is.
    #[tokio::test]
    async fn a_comment_read_that_fails_otherwise_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;
        let err = api(&server.uri())
            .comment_delete_target("5", CommentKind::Footer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    /// When the read as the other kind fails other than with a 404, that
    /// failure is reported, not a missing comment.
    #[tokio::test]
    async fn a_failed_read_as_the_other_kind_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/inline-comments/5"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let err = api(&server.uri())
            .comment_delete_target("5", CommentKind::Footer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[tokio::test]
    async fn a_comment_on_server_dc_is_checked_as_the_delete_checks_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "5", "type": "comment", "title": "Re: x",
                "extensions": {"location": "inline"}
            })))
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        assert_eq!(
            api.comment_delete_target("5", CommentKind::Inline)
                .await
                .unwrap(),
            "inline comment 5"
        );
        let err = api
            .comment_delete_target("5", CommentKind::Footer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not a footer comment"), "{err}");
    }

    #[tokio::test]
    async fn an_attachment_is_named_with_its_title_and_holder() {
        let server = MockServer::start().await;
        for (id, holder) in [
            ("att1", serde_json::json!({"pageId": "456"})),
            ("att2", serde_json::json!({"blogPostId": "789"})),
            ("att3", serde_json::json!({"customContentId": "12"})),
            ("att4", serde_json::json!({})),
        ] {
            let mut body = serde_json::json!({"id": id, "title": "report.pdf"});
            body.as_object_mut()
                .unwrap()
                .extend(holder.as_object().unwrap().clone());
            serve(&server, &format!("/wiki/api/v2/attachments/{id}"), body).await;
        }
        let api = api(&server.uri());
        for (id, expected) in [
            ("att1", "attachment att1 (report.pdf on page 456)"),
            ("att2", "attachment att2 (report.pdf on blog post 789)"),
            ("att3", "attachment att3 (report.pdf on custom content 12)"),
            ("att4", "attachment att4 (report.pdf)"),
        ] {
            let target = api.attachment_delete_target(id).await.unwrap();
            assert_eq!(target.name, expected);
            assert_eq!(target.status, None);
        }
        let err = api.attachment_delete_target("att9").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Attachment att9 does not exist, or you cannot see it, so nothing was deleted"
        );
    }

    /// rust-works/jiraiya#494: the status Confluence gives is passed on, so
    /// a trashed attachment can be told from a current one.
    #[tokio::test]
    async fn an_attachment_is_read_with_its_status() {
        let server = MockServer::start().await;
        for status in ["current", "trashed"] {
            serve(
                &server,
                &format!("/wiki/api/v2/attachments/att-{status}"),
                serde_json::json!({"id": "att1", "title": "a.png", "status": status}),
            )
            .await;
        }
        let api = api(&server.uri());
        for status in ["current", "trashed"] {
            let target = api
                .attachment_delete_target(&format!("att-{status}"))
                .await
                .unwrap();
            assert_eq!(target.status.as_deref(), Some(status));
        }
    }

    /// On Server and Data Center an attachment in the trash is read too, so
    /// it can still be purged.
    #[tokio::test]
    async fn a_trashed_attachment_on_server_dc_is_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/content/att1"))
            .and(wiremock::matchers::query_param("status", "any"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "att1", "type": "attachment", "status": "trashed", "title": "a.png",
                "container": {"id": "456", "type": "page"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let target = api.attachment_delete_target("att1").await.unwrap();
        assert!(
            target.name.starts_with("attachment att1 (a.png"),
            "{}",
            target.name
        );
        assert_eq!(target.status.as_deref(), Some("trashed"));
    }

    #[tokio::test]
    async fn the_labels_of_a_page_are_read_or_the_page_is_missing() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/pages/456/labels",
            serde_json::json!({"results": [{"id": "1", "name": "a", "prefix": "global"}]}),
        )
        .await;
        let api = api(&server.uri());
        assert_eq!(
            api.label_removal_target(ConfluenceContentType::Page, "456")
                .await
                .unwrap(),
            vec!["a".to_string()]
        );
        let err = api
            .label_removal_target(ConfluenceContentType::BlogPost, "9")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Blog post 9 does not exist, or you cannot see it, so nothing was removed"
        );
        // Neither a page nor a blog post: named as the page asked for.
        let err = api
            .label_removal_target(ConfluenceContentType::Page, "9")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Page 9 does not exist, or you cannot see it, so nothing was removed"
        );
    }

    #[tokio::test]
    async fn a_restriction_is_in_place_or_not_or_its_page_is_missing() {
        let server = MockServer::start().await;
        let user = "0123456789abcdef01234567";
        Mock::given(method("GET"))
            .and(path(
                "/wiki/rest/api/content/456/restriction/byOperation/read/user",
            ))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        serve(
            &server,
            "/wiki/api/v2/pages/457",
            serde_json::json!({"id": "457", "status": "current", "title": "T", "spaceId": "1", "version": {"number": 1}}),
        )
        .await;
        let api = api(&server.uri());
        let resolve = |page: &'static str| {
            let api = &api;
            async move {
                api.resolve_restriction(page, "read", Some(user), None)
                    .await
                    .unwrap()
            }
        };
        assert!(api
            .restriction_in_place("456", &resolve("456").await)
            .await
            .unwrap());
        assert!(!api
            .restriction_in_place("457", &resolve("457").await)
            .await
            .unwrap());
        // A blog post's ID is read as one before the page is called missing.
        serve(
            &server,
            "/wiki/api/v2/blogposts/459",
            serde_json::json!({"id": "459", "status": "current", "title": "B", "spaceId": "1", "version": {"number": 1}}),
        )
        .await;
        assert!(!api
            .restriction_in_place("459", &resolve("459").await)
            .await
            .unwrap());
        let err = api
            .restriction_in_place("458", &resolve("458").await)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Page 458 does not exist, or you cannot see it, so nothing was revoked"
        );
    }

    #[tokio::test]
    async fn a_restriction_read_that_fails_otherwise_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let api = api(&server.uri());
        let restriction = api
            .resolve_restriction("456", "read", Some("0123456789abcdef01234567"), None)
            .await
            .unwrap();
        let err = api
            .restriction_in_place("456", &restriction)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[test]
    fn a_value_without_a_holder_names_none() {
        assert_eq!(holder(&serde_json::json!({"pageId": ""})), "");
    }
}
