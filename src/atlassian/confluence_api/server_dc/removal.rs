//! The Confluence Server and Data Center forms of deleting pages, blog posts,
//! attachments and comments.
//!
//! `DELETE /rest/api/content/{id}` deletes content of any type there: it
//! moves current content that can be trashed (pages, blog posts,
//! attachments) to the trash, with `status=trashed` purges trashed content,
//! and deletes other content (comments) permanently. Cloud's v2 endpoints
//! each take one type and answer 404 for an ID of another, so here the
//! content is read first, and its type checked, before anything is deleted.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::ensure_type;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{
    ensure_removal_not_stopped, is_not_found, ConfluenceApi, ContentRemoval, RemovalSubject,
};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType, ConfluenceVersion};

/// The v1 query that purges trashed content.
const PURGE: &str = "status=trashed";

/// The v1 query string of each `DELETE` that `removal` sends, in order.
/// Discarding a draft has no v1 form in jiraiya.
pub(in crate::atlassian::confluence_api) fn v1_queries(
    removal: ContentRemoval,
) -> &'static [Option<&'static str>] {
    match removal {
        ContentRemoval::Trash => &[None],
        ContentRemoval::TrashThenPurge => &[None, Some(PURGE)],
        ContentRemoval::Purge => &[Some(PURGE)],
        ContentRemoval::Discard => &[],
    }
}

/// v1 content, as far as a delete reads it.
#[derive(Deserialize)]
struct V1Removable {
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    version: Option<ConfluenceVersion>,
    #[serde(default)]
    extensions: Option<V1CommentExtensions>,
    #[serde(default)]
    body: Option<V1CommentBody>,
}

/// The `body` of a v1 comment, read in the storage format.
#[derive(Deserialize)]
struct V1CommentBody {
    #[serde(default)]
    storage: Option<V1StorageBody>,
}

/// A body in the storage format.
#[derive(Deserialize)]
struct V1StorageBody {
    #[serde(default)]
    value: Option<String>,
}

/// The `extensions` of a v1 comment.
#[derive(Deserialize)]
struct V1CommentExtensions {
    #[serde(default)]
    location: Option<String>,
}

impl ConfluenceApi {
    /// The title, status and version of page or blog post `id` on Server and
    /// Data Center: `GET /rest/api/content/{id}?status=any&expand=version`,
    /// which finds current and trashed content. Fails when `id` is content of
    /// another type.
    pub(in crate::atlassian::confluence_api) async fn v1_removal_subject(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<RemovalSubject> {
        let query = "?status=any&expand=version";
        let Some(found) = self.v1_content::<V1Removable>(id, query).await? else {
            anyhow::bail!(
                "{} {id} not found or insufficient permissions. Confluence returns 404 when the \
                 API user cannot see the {content_type}, and on Server/Data Center for a draft \
                 that has never been published, which jiraiya cannot delete there yet.",
                content_type.capitalized()
            );
        };
        ensure_type(
            id,
            found.content_type.as_deref(),
            content_type.as_str(),
            &format!("a {content_type}"),
            "nothing was deleted",
        )?;
        Ok(RemovalSubject {
            title: found.title,
            status: found.status.unwrap_or_else(|| "current".to_string()),
            version: found.version.map(|version| version.number),
            space_id: None,
            parent: None,
            live_doc: false,
        })
    }

    /// Sends the v1 `DELETE` requests of `removal` for content `id`, which
    /// `what` names in errors, in order. Only a purge follows another
    /// request, the move to the trash, so its failure says the content was
    /// left in the trash. A cancelled call sends no purge
    /// ([`ensure_removal_not_stopped`]).
    pub(in crate::atlassian::confluence_api) async fn v1_remove(
        &self,
        id: &str,
        what: &str,
        removal: ContentRemoval,
    ) -> Result<()> {
        let url = self.content_url(id)?;
        for (i, query) in v1_queries(removal).iter().enumerate() {
            ensure_removal_not_stopped(removal, i, what, id, None)?;
            let url = match query {
                Some(query) => format!("{url}?{query}"),
                None => url.clone(),
            };
            let sent = self.v1_delete(&url, what, id).await;
            if i == 0 {
                sent?;
            } else {
                sent.with_context(|| format!("{what} {id} was moved to the trash but not purged"))?;
            }
        }
        Ok(())
    }

    /// One v1 `DELETE` of content `id`, which `what` names.
    async fn v1_delete(&self, url: &str, what: &str, id: &str) -> Result<()> {
        let response = self.client.delete(url).await?;
        match AtlassianClient::ensure_success(response).await {
            Err(error) if is_not_found(&error) => anyhow::bail!(
                "{what} {id} not found or insufficient permissions. Confluence returns 404 when \
                 the API user lacks the space permission to delete it."
            ),
            sent => sent.map(drop),
        }
    }

    /// The `DELETE /rest/api/content/{id}` of
    /// [`Self::delete_page_comment`] on Server and Data Center, sent once
    /// [`Self::v1_check_comment`] has passed. Comments do not go to the trash,
    /// there as on Cloud.
    pub(in crate::atlassian::confluence_api) async fn v1_delete_comment(
        &self,
        id: &str,
    ) -> Result<()> {
        let url = self.content_url(id)?;
        self.v1_delete(&url, "Comment", id).await
    }

    /// Reads comment `id` on Server and Data Center and checks that it is a
    /// comment, of `kind` when Confluence gives its location: the check
    /// [`Self::comment_delete_target`] makes before a delete or its dry run
    /// (rust-works/jiraiya#490). Returns its body in the storage format, when
    /// given.
    pub(in crate::atlassian::confluence_api) async fn v1_check_comment(
        &self,
        id: &str,
        kind: CommentKind,
    ) -> Result<Option<String>> {
        let Some(found) = self
            .v1_content::<V1Removable>(id, "?expand=body.storage")
            .await?
        else {
            anyhow::bail!("No Confluence comment has ID {id}, so nothing was deleted");
        };
        ensure_type(
            id,
            found.content_type.as_deref(),
            "comment",
            "a comment",
            "nothing was deleted",
        )?;
        if let Some(location) = found.extensions.and_then(|x| x.location) {
            let footer = location == "footer";
            if footer != (kind == CommentKind::Footer) {
                let asked = match kind {
                    CommentKind::Footer => "a footer",
                    CommentKind::Inline => "an inline",
                };
                anyhow::bail!(
                    "Comment {id} is not {asked} comment (Confluence gives its location as \
                     {location:?}), so nothing was deleted"
                );
            }
        }
        Ok(found.body.and_then(|b| b.storage).and_then(|s| s.value))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::tests::{pat, sent, CONTEXT};
    use super::*;
    use crate::atlassian::confluence_api::ContentRemoval::{Discard, Purge, Trash, TrashThenPurge};
    use crate::atlassian::confluence_api::OnReplies;
    use crate::atlassian::confluence_types::ConfluenceContentType::{BlogPost, Page};
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};
    use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};

    /// Answers `GET {CONTEXT}/rest/api/content/{id}` with `body`.
    async fn content(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("{CONTEXT}/rest/api/content/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Answers every `DELETE` with `status`.
    async fn deletes(server: &MockServer, status: u16) {
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(status))
            .mount(server)
            .await;
    }

    /// A delete's default: a comment with replies is refused.
    const REFUSE: OnReplies = OnReplies::Refuse(None);

    /// Answers the listing of the replies of comment `id` with `results`.
    async fn replies(server: &MockServer, id: &str, results: Value) {
        Mock::given(method("GET"))
            .and(path(format!(
                "{CONTEXT}/rest/api/content/{id}/child/comment"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": results})))
            .mount(server)
            .await;
    }

    /// v1 content `12345` of `content_type` in `status`.
    fn item(content_type: &str, status: &str) -> Value {
        json!({"id": "12345", "type": content_type, "status": status, "title": "A title"})
    }

    #[test]
    fn each_removal_has_its_v1_queries() {
        assert_eq!(v1_queries(Trash), [None]);
        assert_eq!(v1_queries(TrashThenPurge), [None, Some("status=trashed")]);
        assert_eq!(v1_queries(Purge), [Some("status=trashed")]);
        assert!(v1_queries(Discard).is_empty());
    }

    #[tokio::test]
    async fn pages_and_blog_posts_are_deleted_by_their_status() {
        for (content_type, type_name) in [(Page, "page"), (BlogPost, "blogpost")] {
            for (status, purge, deletes_sent) in [
                ("current", false, vec![""]),
                ("current", true, vec!["", "?status=trashed"]),
                ("trashed", true, vec!["?status=trashed"]),
            ] {
                let server = MockServer::start().await;
                content(&server, "12345", item(type_name, status)).await;
                deletes(&server, 204).await;
                pat(&server)
                    .delete_content(content_type, "12345", purge)
                    .await
                    .unwrap();
                let mut expected = vec![
                    "GET /confluence/rest/api/content/12345?status=any&expand=version".to_string(),
                ];
                expected.extend(
                    deletes_sent
                        .iter()
                        .map(|query| format!("DELETE /confluence/rest/api/content/12345{query}")),
                );
                assert_eq!(
                    sent(&server).await,
                    expected,
                    "{type_name} {status} {purge}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_delete_refuses_another_type_a_trashed_item_and_a_missing_one() {
        let server = MockServer::start().await;
        content(&server, "12345", item("blogpost", "current")).await;
        content(&server, "777", item("page", "trashed")).await;
        content(&server, "att1", item("attachment", "current")).await;
        deletes(&server, 204).await;
        let api = pat(&server);
        for (id, expected) in [
            (
                "12345",
                "Confluence content 12345 is a blog post, not a page, so nothing was deleted",
            ),
            ("777", "Page 777 is already in the trash"),
            (
                "att1",
                "Confluence content att1 is an attachment, not a page, so nothing was deleted",
            ),
            ("404", "Page 404 not found or insufficient permissions"),
        ] {
            let error = api.delete_page(id, false).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));
    }

    /// rust-works/jiraiya#625: a cancel that arrives during the move to the
    /// trash stops the purge, and one that came before stops both.
    #[tokio::test]
    async fn a_cancelled_removal_does_not_purge_after_the_move_to_the_trash() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        Mock::given(method("DELETE"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(204),
            })
            .mount(&server)
            .await;
        let api = pat(&server);
        for (token, expected) in [
            (
                token,
                "The request was cancelled, so jiraiya sent no further request: Attachment att7 \
                 was moved to the trash and not purged",
            ),
            (cancelled(), NOTHING_SUBMITTED),
        ] {
            let error =
                interrupt::scope(token, api.v1_remove("att7", "Attachment", TrashThenPurge))
                    .await
                    .unwrap_err();
            assert_eq!(error.downcast::<Cancelled>().unwrap().0, expected);
        }
        assert_eq!(
            sent(&server).await,
            ["DELETE /confluence/rest/api/content/att7"]
        );
    }

    /// rust-works/jiraiya#661: content already in the trash is purged with
    /// one request, which a call cancelled while it reads the content does not
    /// send.
    #[tokio::test]
    async fn a_removal_cancelled_while_reading_does_not_purge_trashed_content() {
        // A page's and a blog post's read asks for the version too, which a
        // purge asked about is held to (rust-works/jiraiya#700).
        let content = "status=any&expand=version";
        for (id, type_name, what, query) in [
            ("12345", "page", "Page", content),
            ("777", "blogpost", "Blog post", content),
            ("att7", "attachment", "Attachment", "status=any"),
        ] {
            let server = MockServer::start().await;
            let token = CancellationToken::new();
            Mock::given(method("GET"))
                .and(path(format!("{CONTEXT}/rest/api/content/{id}")))
                .respond_with(CancelOnRequest {
                    token: token.clone(),
                    response: ResponseTemplate::new(200).set_body_json(
                        json!({"id": id, "type": type_name, "status": "trashed", "title": "t"}),
                    ),
                })
                .mount(&server)
                .await;
            deletes(&server, 204).await;
            let api = pat(&server);

            let removal = async {
                match what {
                    "Page" => api.delete_page(id, true).await,
                    "Blog post" => api.delete_blog_post(id, true).await,
                    _ => api.delete_attachment(id, true).await,
                }
            };
            let error = interrupt::scope(token, removal).await.unwrap_err();

            assert_eq!(
                error.downcast::<Cancelled>().unwrap().0,
                format!(
                    "{NOTHING_SUBMITTED}: {what} {id} was not purged and is still in the trash"
                )
            );
            assert_eq!(
                sent(&server).await,
                [format!("GET {CONTEXT}/rest/api/content/{id}?{query}")]
            );
        }
    }

    #[tokio::test]
    async fn a_failed_delete_says_what_was_left() {
        let server = MockServer::start().await;
        deletes(&server, 404).await;
        let error = pat(&server)
            .send_removal(BlogPost, "12345", Trash, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Blog post 12345 not found or insufficient permissions"),
            "{error}"
        );

        server.reset().await;
        Mock::given(method("DELETE"))
            .and(query_param("status", "trashed"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        deletes(&server, 204).await;
        let error = pat(&server)
            .send_removal(Page, "12345", TrashThenPurge, None)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Page 12345 was moved to the trash but not purged"
        );
    }

    #[tokio::test]
    async fn the_subject_of_a_removal_is_read_without_its_body() {
        let server = MockServer::start().await;
        content(
            &server,
            "12345",
            json!({"id": "12345", "type": "page", "title": "A title", "version": {"number": 3}}),
        )
        .await;
        content(&server, "777", json!({"id": "777", "title": "Untyped"})).await;
        let api = pat(&server);
        assert_eq!(
            api.removal_subject(Page, "12345").await.unwrap(),
            RemovalSubject {
                title: "A title".to_string(),
                status: "current".to_string(),
                version: Some(3),
                space_id: None,
                parent: None,
                live_doc: false,
            }
        );
        let error = api.removal_subject(Page, "777").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Confluence did not say what content 777 is, so nothing was deleted"
        );
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/12345?status=any&expand=version",
                "GET /confluence/rest/api/content/777?status=any&expand=version"
            ]
        );
    }

    #[tokio::test]
    async fn the_removal_paths_follow_the_deployment() {
        let server = MockServer::start().await;
        assert_eq!(
            pat(&server)
                .removal_paths(BlogPost, "12345", TrashThenPurge)
                .unwrap(),
            [
                "/confluence/rest/api/content/12345",
                "/confluence/rest/api/content/12345?status=trashed"
            ]
        );
        let cloud = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        );
        assert_eq!(
            cloud.removal_paths(BlogPost, "12345", Purge).unwrap(),
            ["/wiki/api/v2/blogposts/12345?purge=true"]
        );
        assert_eq!(
            cloud.removal_paths(Page, "12345", Trash).unwrap(),
            ["/wiki/api/v2/pages/12345"]
        );
        assert!(cloud.removal_paths(Page, "1/2", Trash).is_err());
        assert!(sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#728: on Server and Data Center too, a comment edited
    /// since the question was asked is not deleted.
    #[tokio::test]
    async fn a_comment_edited_since_the_question_is_not_deleted() {
        let server = MockServer::start().await;
        let saying = |text: &str| json!({"id": "c1", "type": "comment", "body": {"storage": {"value": text}}});
        crate::test_support::mount_changed_target(
            &server,
            &format!("{CONTEXT}/rest/api/content/c1"),
            saying("<p>As asked.</p>"),
            saying("<p>Edited.</p>"),
        )
        .await;
        replies(&server, "c1", json!([])).await;
        let api = pat(&server);
        let asked = api
            .comment_delete_target("c1", CommentKind::Footer, REFUSE)
            .await
            .unwrap();

        let err = api
            .delete_page_comment_as_asked("c1", CommentKind::Footer, REFUSE, Some(&asked))
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with("Footer comment c1 was not deleted: its body changed"),
            "{err}"
        );
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));
    }

    #[tokio::test]
    async fn a_comment_is_deleted_once_its_type_and_kind_are_checked() {
        let server = MockServer::start().await;
        content(
            &server,
            "c1",
            json!({"id": "c1", "type": "comment", "extensions": {"location": "footer"}}),
        )
        .await;
        content(
            &server,
            "c2",
            json!({"id": "c2", "type": "comment", "extensions": {"location": "inline"}}),
        )
        .await;
        content(&server, "c3", json!({"id": "c3", "type": "comment"})).await;
        content(&server, "12345", item("page", "current")).await;
        for id in ["c1", "c2", "c3"] {
            replies(&server, id, json!([])).await;
        }
        deletes(&server, 204).await;
        let api = pat(&server);
        api.delete_page_comment("c1", CommentKind::Footer, REFUSE)
            .await
            .unwrap();
        api.delete_page_comment("c2", CommentKind::Inline, REFUSE)
            .await
            .unwrap();
        api.delete_page_comment("c3", CommentKind::Inline, REFUSE)
            .await
            .unwrap();
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/c1?expand=body.storage",
                "GET /confluence/rest/api/content/c1/child/comment?limit=250",
                "DELETE /confluence/rest/api/content/c1",
                "GET /confluence/rest/api/content/c2?expand=body.storage",
                "GET /confluence/rest/api/content/c2/child/comment?limit=250",
                "DELETE /confluence/rest/api/content/c2",
                "GET /confluence/rest/api/content/c3?expand=body.storage",
                "GET /confluence/rest/api/content/c3/child/comment?limit=250",
                "DELETE /confluence/rest/api/content/c3",
            ]
        );

        server.reset().await;
        content(
            &server,
            "c1",
            json!({"id": "c1", "type": "comment", "extensions": {"location": "footer"}}),
        )
        .await;
        content(
            &server,
            "c2",
            json!({"id": "c2", "type": "comment", "extensions": {"location": "inline"}}),
        )
        .await;
        content(&server, "c4", json!({"id": "c4"})).await;
        content(&server, "12345", item("page", "current")).await;
        deletes(&server, 204).await;
        for (id, kind, expected) in [
            (
                "c2",
                CommentKind::Footer,
                "Comment c2 is not a footer comment (Confluence gives its location as \"inline\")",
            ),
            (
                "c1",
                CommentKind::Inline,
                "Comment c1 is not an inline comment (Confluence gives its location as \"footer\")",
            ),
            (
                "12345",
                CommentKind::Footer,
                "Confluence content 12345 is a page, not a comment",
            ),
            (
                "404",
                CommentKind::Footer,
                "No Confluence comment has ID 404",
            ),
            (
                "c4",
                CommentKind::Footer,
                "Confluence did not say what content c4 is, so nothing was deleted",
            ),
        ] {
            let error = api
                .delete_page_comment(id, kind, REFUSE)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));
    }

    /// rust-works/jiraiya#496: a comment with replies is deleted only when
    /// they may be left behind.
    #[tokio::test]
    async fn a_comment_with_replies_is_deleted_only_when_allowed() {
        let server = MockServer::start().await;
        content(&server, "c1", json!({"id": "c1", "type": "comment"})).await;
        replies(&server, "c1", json!([{"id": "c2"}])).await;
        deletes(&server, 204).await;
        let api = pat(&server);
        let error = api
            .delete_page_comment("c1", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("it has 1 direct reply (c2)"), "{error}");
        assert!(sent(&server).await.iter().all(|r| r.starts_with("GET ")));

        let deleted = api
            .delete_page_comment("c1", CommentKind::Footer, OnReplies::Orphan)
            .await
            .unwrap();
        assert!(deleted.replies_warning().is_some());
        assert_eq!(
            sent(&server).await.last().unwrap(),
            "DELETE /confluence/rest/api/content/c1"
        );
    }

    /// Server and Data Center read what a label command's ID is from v1, which
    /// shows content of any type: a blog post's ID given as a page's is a blog
    /// post's, and anything but a page or blog post is refused.
    #[tokio::test]
    async fn the_labels_of_the_content_an_id_names_are_found_on_server_and_dc() {
        use crate::atlassian::confluence_api::LABELS_CLI;
        let server = MockServer::start().await;
        content(&server, "1", json!({"id": "1", "type": "page"})).await;
        content(&server, "2", json!({"id": "2", "type": "blogpost"})).await;
        content(&server, "3", json!({"id": "3", "type": "attachment"})).await;
        content(&server, "4", json!({"id": "4"})).await;
        for id in ["1", "2", "4"] {
            Mock::given(method("GET"))
                .and(path(format!("{CONTEXT}/rest/api/content/{id}/label")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "results": [{"id": "9", "name": "news", "prefix": "global"}],
                    "start": 0, "limit": 200, "size": 1, "_links": {}
                })))
                .mount(&server)
                .await;
        }
        let api = pat(&server);
        for (id, asked, found) in [
            ("1", Page, Page),
            ("2", Page, BlogPost),
            ("2", BlogPost, BlogPost),
            // v1 does not say: the asked type stands.
            ("4", BlogPost, BlogPost),
        ] {
            let (is, labels) = api.find_labels(asked, id, LABELS_CLI, None).await.unwrap();
            assert_eq!((is, labels.len()), (found, 1), "{id} as {asked}");
        }
        let error = api
            .find_labels(BlogPost, "1", LABELS_CLI, None)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "1 is a page, not a blog post: drop `--blog` for a page"
        );
        let error = api
            .find_labels(Page, "3", LABELS_CLI, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("is of type attachment, not a page or blog post"),
            "{error}"
        );
        // No such content: the label request answers.
        let error = api
            .find_labels(Page, "5", LABELS_CLI, Some("removed"))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Page 5 does not exist, or you cannot see it, so nothing was removed"
        );
    }
}
