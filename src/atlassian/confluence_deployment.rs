//! Which Confluence REST API a client speaks, and what it refuses on Server
//! and Data Center.
//!
//! Confluence Cloud serves REST API v2 (`/wiki/api/v2`) and the v1 API under
//! the `/wiki` context (`/wiki/rest/api`), with bodies as ADF. Server and Data
//! Center serve only v1, at `/rest/api` under the instance URL (which already
//! holds any context path), with bodies in storage format, and identify users
//! by user name or user key rather than account ID. The authentication mode
//! tells the two apart, as it does for `auth_identity`: an API token (Basic
//! auth) is Cloud, a personal access token (Bearer) is Server or Data Center.
//!
//! A v1 call whose request and response are the same on both builds its URL
//! with `AtlassianClient::confluence_rest_url`. A call that has no Server/Data
//! Center form in jiraiya yet starts with
//! `AtlassianClient::require_confluence_cloud`, which refuses it under a
//! personal access token before anything is sent. `docs/user-guide.md` lists
//! both. Jira's counterpart is [`crate::atlassian::jira_deployment`].

use anyhow::Result;
use thiserror::Error;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::request_url::{confluence_next_url, rest_next_url};

/// Why a Confluence call has no Server/Data Center form in jiraiya yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfluenceServerDcGap {
    /// The request or response carries a body, which Cloud sends as ADF and
    /// Server/Data Center in storage format.
    RichText,
    /// Server and Data Center have no endpoint for it.
    CloudOnly,
    /// The call uses REST API v2. Server and Data Center serve the same data
    /// only through v1, with another request, paging or response.
    V1Form,
    /// Server and Data Center serve the same endpoint, but its request or
    /// response differs.
    ResponseShape,
    /// Users are named by Cloud account ID, which Server and Data Center do
    /// not have.
    AccountIds,
    /// The call deletes a draft, and the Server/Data Center REST reference does
    /// not say what that deletes when the page has been published.
    DraftDelete,
}

impl ConfluenceServerDcGap {
    /// The reason, for the error message.
    const fn reason(self) -> &'static str {
        match self {
            Self::RichText => {
                "it reads or writes the body as ADF, and Server and Data Center use storage \
                 format instead (`--format storage`, MCP `format: \"storage\"`, on `confluence` \
                 and `confluence blog` `read`, `write` and `create`, and on `comment \
                 list/add/reply/edit`, passes it through as it is)"
            }
            Self::CloudOnly => "it uses an endpoint that only Confluence Cloud serves",
            Self::V1Form => {
                "it uses REST API v2, and jiraiya does not yet speak the v1 form that Server and \
                 Data Center serve instead"
            }
            Self::ResponseShape => {
                "Server and Data Center take or answer it in a form jiraiya does not handle yet"
            }
            Self::AccountIds => {
                "it names users by account ID, and Server and Data Center name them by user \
                 name instead"
            }
            Self::DraftDelete => {
                "their REST API reference does not say that deleting a draft leaves a \
                 published page alone (discard the draft in Confluence itself)"
            }
        }
    }
}

/// A Confluence call refused because the client is signed in with a personal
/// access token (Server or Data Center) and the call has no form there yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "{what} is not supported on Confluence Server/Data Center yet: {}, so nothing was sent. \
     See \"Confluence Server and Data Center\" in the user guide for what works there",
    gap.reason()
)]
pub struct ConfluenceServerDcUnsupported {
    /// What was refused, as the start of a sentence.
    pub what: &'static str,
    /// Why.
    pub gap: ConfluenceServerDcGap,
}

impl AtlassianClient {
    /// `{instance}/wiki/rest/api/{path}` on Confluence Cloud (an API token),
    /// `{instance}/rest/api/{path}` on Server and Data Center (a personal
    /// access token). `path` has no leading slash and is already encoded.
    pub(crate) fn confluence_rest_url(&self, path: &str) -> String {
        let context = match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => "/wiki",
            AuthMode::Bearer => "",
        };
        format!("{}{context}/rest/api/{path}", self.instance_url())
    }

    /// Whether the client is signed in with a personal access token, and so
    /// talks to Confluence Server or Data Center.
    pub(crate) fn is_confluence_server_dc(&self) -> bool {
        matches!(self.auth_mode(), AuthMode::Bearer)
    }

    /// Resolves a `_links.next` value to the URL of the next page: against
    /// `{instance}/wiki` on Confluence Cloud, and against the instance URL
    /// (which holds any context path) on Server and Data Center. See
    /// [`rest_next_url`].
    pub(crate) fn confluence_rest_next_url(&self, next: &str) -> String {
        if self.is_confluence_server_dc() {
            rest_next_url(self.instance_url(), next)
        } else {
            confluence_next_url(self.instance_url(), next)
        }
    }

    /// Fails with [`ConfluenceServerDcUnsupported`] when the client is signed
    /// in with a personal access token, so a call with no Server/Data Center
    /// form is refused before it sends anything. `what` names the call.
    pub(crate) fn require_confluence_cloud(
        &self,
        what: &'static str,
        gap: ConfluenceServerDcGap,
    ) -> Result<()> {
        match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => Ok(()),
            AuthMode::Bearer => Err(ConfluenceServerDcUnsupported { what, gap }.into()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::{markdown_to_validated_adf, ValidatedAdfDocument};
    use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::confluence_api::{ConfluenceApi, ContentRemoval, OnReplies, StaleQuery};
    use crate::atlassian::confluence_task::{TaskFilter, TaskQuery, TaskStatus};
    use crate::atlassian::confluence_types::{
        CommentKind, ConfluenceAttachment, ConfluenceContentType, ConfluenceUpdateBody,
        ConfluenceUpdateRequest, ConfluenceUpdateVersion, ConfluenceVersionRestoreParams,
        ConfluenceVersionRestoreRequest, CopyDestination, CopyOptions, CrossSpaceMove,
        InlineAnchor, MovePosition, NewFolder, PageStatus, PageUpdate, SearchExcerpt, SinceFilter,
        TitleOptions, VersionRestore, WatchTarget, WatcherListOptions,
    };
    use crate::atlassian::confluence_types::{GeneralAccess, RestrictionReadOptions};
    use crate::atlassian::editor_draft::OnEditorDraft;

    use ConfluenceContentType::{BlogPost, Page};
    use ConfluenceServerDcGap::{
        AccountIds, CloudOnly, DraftDelete, ResponseShape, RichText, V1Form,
    };

    fn cloud(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    fn pat_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn pat(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(pat_client(server))
    }

    fn adf() -> ValidatedAdfDocument {
        markdown_to_validated_adf("text").unwrap()
    }

    fn page_item() -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Old".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: Page,
                space_key: "SPACE".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    fn page_update() -> PageUpdate {
        PageUpdate {
            content_type: Page,
            page_id: "12345".to_string(),
            title: "Title".to_string(),
            version: 2,
            based_on: 1,
            unchecked: None,
            from_trash: false,
            request: ConfluenceUpdateRequest {
                id: "12345".to_string(),
                status: "current".to_string(),
                title: "Title".to_string(),
                body: ConfluenceUpdateBody {
                    representation: "atlas_doc_format".to_string(),
                    value: "{}".to_string(),
                },
                version: ConfluenceUpdateVersion {
                    number: 2,
                    message: None,
                },
                owner_id: None,
            },
        }
    }

    fn version_restore() -> VersionRestore {
        VersionRestore {
            content_type: Page,
            page_id: "12345".to_string(),
            title: "Title".to_string(),
            restored_title: None,
            current_version: 3,
            version: 1,
            unchecked: None,
            current_body: None,
            live_doc: false,
            request: ConfluenceVersionRestoreRequest {
                operation_key: "restore",
                params: ConfluenceVersionRestoreParams {
                    version_number: 1,
                    message: None,
                    restore_title: false,
                },
            },
        }
    }

    fn attachment(server: &MockServer) -> ConfluenceAttachment {
        ConfluenceAttachment {
            id: "att1".to_string(),
            title: "a.txt".to_string(),
            media_type: None,
            file_size: None,
            download_url: Some(format!("{}/wiki/download/a.txt", server.uri())),
            version: None,
            page_id: None,
            file_id: None,
        }
    }

    /// Every request `server` received, as `METHOD /path?query`.
    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    /// The refusal in `result`, if it is one.
    fn refusal<T>(result: &Result<T>) -> Option<ConfluenceServerDcUnsupported> {
        result
            .as_ref()
            .err()
            .and_then(|err| err.downcast_ref::<ConfluenceServerDcUnsupported>())
            .copied()
    }

    /// Runs `$call` with `$c` bound to a Cloud API and then to a PAT API,
    /// against a server that answers 404 to everything. It must send
    /// `$method /wiki/rest/api/$path` with the first and `$method
    /// /rest/api/$path` with the second, and the PAT nothing under `/wiki`.
    macro_rules! routes {
        ($server:ident, |$c:ident| $call:expr, $method:literal, $path:expr) => {{
            for (api, context) in [(cloud(&$server), "/wiki"), (pat(&$server), "")] {
                $server.reset().await;
                let $c = &api;
                let result = $call.await;
                assert_eq!(refusal(&result), None, "{}", stringify!($call));
                let sent = sent(&$server).await;
                let expected = format!("{} {context}/rest/api/{}", $method, $path);
                assert_eq!(sent, vec![expected], "{}", stringify!($call));
            }
        }};
    }

    /// Runs `$call` with `$c` bound to a PAT API, which must refuse it for
    /// `$gap` without sending anything, and then to a Cloud API, which must
    /// not refuse it and, unless `quiet` is given, must send something.
    macro_rules! refused {
        ($server:ident, |$c:ident| $call:expr, $gap:expr) => {{
            refused!($server, |$c| $call, $gap, sends);
            assert!(
                !sent(&$server).await.is_empty(),
                "{} sent nothing on Cloud",
                stringify!($call)
            );
        }};
        ($server:ident, |$c:ident| $call:expr, $gap:expr, $cloud:ident) => {{
            $server.reset().await;
            let api = pat(&$server);
            let $c = &api;
            let result = $call.await;
            assert_eq!(
                refusal(&result).map(|r| r.gap),
                Some($gap),
                "{}",
                stringify!($call)
            );
            assert!(
                sent(&$server).await.is_empty(),
                "{} sent a request with a PAT",
                stringify!($call)
            );

            $server.reset().await;
            let api = cloud(&$server);
            let $c = &api;
            let result = $call.await;
            assert_eq!(refusal(&result), None, "{}", stringify!($call));
        }};
    }

    /// Runs `$call` against a PAT API and a server that answers 404 to
    /// everything: it must fail without being refused, after sending exactly
    /// `$expected`.
    macro_rules! v1 {
        ($server:ident, $api:ident, $call:expr, $expected:literal) => {{
            $server.reset().await;
            let $api = pat(&$server);
            let error = $call.await.err().expect($expected);
            assert_eq!(refusal::<()>(&Err(error)), None, "{}", $expected);
            assert_eq!(sent(&$server).await, vec![$expected.to_string()]);
        }};
    }

    #[test]
    fn the_rest_url_follows_the_auth_mode() {
        let cloud = AtlassianClient::new("https://example.atlassian.net/", "a@b.c", "t").unwrap();
        assert_eq!(
            cloud.confluence_rest_url("content/1/label"),
            "https://example.atlassian.net/wiki/rest/api/content/1/label"
        );
        assert!(cloud
            .require_confluence_cloud("Anything", CloudOnly)
            .is_ok());

        let server = AtlassianClient::with_auth(
            "https://confluence.example.com/confluence",
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        assert_eq!(
            server.confluence_rest_url("content/1/label"),
            "https://confluence.example.com/confluence/rest/api/content/1/label"
        );
    }

    #[test]
    fn the_refusal_names_the_call_and_the_reason() {
        let server = AtlassianClient::with_auth(
            "https://confluence.example.com",
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        for (gap, reason) in [
            (RichText, "the body as ADF"),
            (CloudOnly, "only Confluence Cloud serves"),
            (V1Form, "REST API v2"),
            (ResponseShape, "in a form jiraiya does not handle"),
            (AccountIds, "by account ID"),
            (DraftDelete, "discard the draft in Confluence itself"),
        ] {
            let err = server
                .require_confluence_cloud("Reading a Confluence thing", gap)
                .unwrap_err();
            let message = err.to_string();
            assert!(
                message.starts_with(
                    "Reading a Confluence thing is not supported on Confluence Server/Data \
                     Center yet: "
                ),
                "{message}"
            );
            assert!(message.contains(reason), "{message}");
            assert!(message.contains("nothing was sent"), "{message}");
            assert!(
                message.contains("\"Confluence Server and Data Center\""),
                "{message}"
            );
            assert_eq!(
                err.downcast_ref::<ConfluenceServerDcUnsupported>(),
                Some(&ConfluenceServerDcUnsupported {
                    what: "Reading a Confluence thing",
                    gap
                })
            );
        }
    }

    #[tokio::test]
    async fn labels_and_watchers_route_by_auth_mode() {
        let s = MockServer::start().await;
        let labels = ["release".to_string()];
        routes!(
            s,
            |c| c.add_labels("12345", &labels),
            "POST",
            "content/12345/label"
        );
        routes!(
            s,
            |c| c.remove_labels_from(Page, "12345", &labels),
            "DELETE",
            "content/12345/label?name=release"
        );
        for (target, path) in [
            (WatchTarget::Content("12345"), "user/watch/content/12345"),
            (WatchTarget::Space("SPACE"), "user/watch/space/SPACE"),
        ] {
            routes!(s, |c| c.watch_status(target, None), "GET", path);
            routes!(s, |c| c.add_watcher(target, None), "POST", path);
            routes!(s, |c| c.remove_watcher(target, None), "DELETE", path);
        }
    }

    #[tokio::test]
    async fn the_routed_calls_read_the_server_answers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/content/12345/label"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"prefix": "global", "name": "Release", "id": "7"}],
                "start": 0, "limit": 200, "size": 1
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/user/watch/space/SPACE"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"watching": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/user/watch/content/12345"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let api = pat(&server);
        assert_eq!(
            api.add_labels("12345", &["release".to_string()])
                .await
                .unwrap(),
            vec!["Release".to_string()]
        );
        assert!(
            api.watch_status(WatchTarget::Space("SPACE"), None)
                .await
                .unwrap()
                .watching
        );
        api.add_watcher(WatchTarget::Content("12345"), None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn verify_auth_reads_the_confluence_user() {
        let server = MockServer::start().await;
        for (route, client) in [
            (
                "/wiki/rest/api/user/current",
                AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
            ),
            ("/rest/api/user/current", pat_client(&server)),
        ] {
            server.reset().await;
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayName": "Alice",
                    "accountId": "abc",
                    "username": "alice"
                })))
                .expect(2)
                .mount(&server)
                .await;
            let api = ConfluenceApi::new(client);
            assert_eq!(api.verify_auth().await.unwrap(), "Alice");
            assert_eq!(api.content(Page).verify_auth().await.unwrap(), "Alice");
            assert!(
                sent(&server).await.iter().all(|r| !r.contains("myself")),
                "{:?}",
                sent(&server).await
            );
        }
    }

    #[tokio::test]
    async fn the_content_type_hint_asks_nothing_under_a_pat() {
        use crate::atlassian::confluence_api::BLOG_FLAG_CLI;
        use crate::atlassian::confluence_types::ConfluenceContentType::BlogPost;
        let s = MockServer::start().await;
        for asked in [Page, BlogPost] {
            let failed: Result<()> =
                Err(crate::atlassian::error::AtlassianError::ApiRequestFailed {
                    status: 404,
                    body: "Cannot find content with id 12345".to_string(),
                }
                .into());
            let error = pat(&s)
                .hint_content_type(failed, asked, "12345", BLOG_FLAG_CLI)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("--blog"), "{error:#}");
            assert!(sent(&s).await.is_empty());
        }
        // Nor does a request that takes a page or a blog post.
        let failed: Result<()> = Err(crate::atlassian::error::AtlassianError::ApiRequestFailed {
            status: 404,
            body: "Cannot find content with id 12345".to_string(),
        }
        .into());
        let error = pat(&s)
            .hint_page_or_blog_post(failed, "12345", BLOG_FLAG_CLI)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("folder"), "{error:#}");
        assert!(sent(&s).await.is_empty());
    }

    #[tokio::test]
    async fn watchers_of_another_user_route_by_user_name_or_key() {
        let s = MockServer::start().await;
        let page = WatchTarget::Content("12345");
        let space = WatchTarget::Space("SPACE");
        v1!(
            s,
            c,
            c.watch_status(page, Some("jblogs")),
            "GET /rest/api/user/watch/content/12345?username=jblogs"
        );
        v1!(
            s,
            c,
            c.add_watcher(page, Some("j blogs&x=1")),
            "POST /rest/api/user/watch/content/12345?username=j%20blogs%26x%3D1"
        );
        v1!(
            s,
            c,
            c.remove_watcher(space, Some("key:ff8080815a58e24c")),
            "DELETE /rest/api/user/watch/space/SPACE?key=ff8080815a58e24c"
        );

        // A blank name or key is never sent: without a user the request would
        // act on the caller.
        for blank in ["", "  ", "key:", "key:  "] {
            for label_or_page in [page, space] {
                s.reset().await;
                let error = pat(&s)
                    .remove_watcher(label_or_page, Some(blank))
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("must not be blank"), "{error:#}");
                assert!(sent(&s).await.is_empty(), "{blank:?}");
            }
        }
    }

    #[tokio::test]
    async fn label_watches_are_refused() {
        let s = MockServer::start().await;
        let label = WatchTarget::Label("release");
        refused!(s, |c| c.watch_status(label, None), CloudOnly);
        refused!(s, |c| c.add_watcher(label, None), CloudOnly);
        refused!(s, |c| c.remove_watcher(label, None), CloudOnly);
    }

    #[tokio::test]
    async fn content_calls_are_refused_by_gap() {
        let s = MockServer::start().await;
        let body = adf();
        let current = page_item();
        refused!(s, |c| c.content(Page).get_content("12345"), RichText);
        refused!(s, |c| c.get_content("12345"), RichText);
        refused!(
            s,
            |c| c.content(Page).update_content("12345", &body, None, None),
            RichText
        );
        refused!(s, |c| c.get_blog_post("12345"), RichText);
        refused!(
            s,
            |c| c.create_content(Page, "SPACE", "T", &body, None, PageStatus::Current),
            RichText
        );
        refused!(
            s,
            |c| c.check_new_content(Page, "SPACE", "T", None, PageStatus::Current),
            RichText
        );
        refused!(
            s,
            |c| c.check_title_change(Page, "12345", &current, Some("New")),
            V1Form
        );
        refused!(s, |c| c.plan_publish_of(Page, "12345", None), RichText);
        refused!(
            s,
            |c| c.plan_trash_restore_of(Page, "12345", None),
            RichText
        );
        refused!(s, |c| c.send_page_update(&page_update()), RichText);
        refused!(
            s,
            |c| c.plan_owner_change(
                "12345",
                "0123456789abcdef01234567",
                false,
                OnEditorDraft::Overwrite,
                None
            ),
            AccountIds
        );
        refused!(
            s,
            |c| c.plan_version_restore_of(Page, "12345", 1, None, false, None),
            CloudOnly
        );
        refused!(s, |c| c.body_at_version_of(Page, "12345", 1), RichText);
        refused!(s, |c| c.send_version_restore(&version_restore()), CloudOnly);
        refused!(s, |c| c.get_content_at_version(Page, "12345", 1), RichText);
        refused!(
            s,
            |c| c.plan_removal(Page, "12345", false, true),
            DraftDelete
        );
        refused!(
            s,
            |c| c.send_removal(Page, "12345", ContentRemoval::Discard, None),
            DraftDelete
        );
        refused!(s, |c| c.discard_draft("12345"), DraftDelete);
        refused!(s, |c| c.discard_content(BlogPost, "12345"), DraftDelete);
    }

    #[tokio::test]
    async fn page_analytics_calls_are_refused() {
        let s = MockServer::start().await;
        let ids = ["12345".to_string()];
        let query = StaleQuery::default();
        refused!(s, |c| c.content_views(&ids, None), CloudOnly);
        refused!(s, |c| c.find_stale(&query), CloudOnly);
        refused!(
            s,
            |c| c.get_like_count(
                crate::atlassian::confluence_api::ConfluenceLikeTargetKind::Page,
                "12345"
            ),
            CloudOnly
        );
        refused!(
            s,
            |c| c.get_like_users(
                crate::atlassian::confluence_api::ConfluenceLikeTargetKind::Page,
                "12345",
                25
            ),
            CloudOnly
        );
        refused!(
            s,
            |c| c.get_likes(
                crate::atlassian::confluence_api::ConfluenceLikeTargetKind::Page,
                "12345",
                true,
                25
            ),
            CloudOnly
        );
    }

    #[tokio::test]
    async fn space_id_lookups_and_blog_listings_are_refused() {
        let s = MockServer::start().await;
        let not_a_page =
            anyhow::Error::from(crate::atlassian::error::AtlassianError::ApiRequestFailed {
                status: 404,
                body: String::new(),
            });
        refused!(s, |c| c.resolve_space_id("SPACE"), V1Form);
        refused!(s, |c| c.list_space_pages("1", None, None, None, 10), V1Form);
        refused!(s, |c| c.list_blog_posts(None, None, None, None, 10), V1Form);
        refused!(s, |c| c.find_container("12345", &not_a_page), V1Form);
        refused!(s, |c| c.get_space_root_pages("1"), V1Form);
    }

    #[tokio::test]
    async fn listings_spaces_and_history_route_to_v1() {
        let s = MockServer::start().await;
        v1!(
            s,
            c,
            c.get_labels_of(Page, "12345"),
            "GET /rest/api/content/12345/label?limit=200"
        );
        v1!(
            s,
            c,
            c.get_children("12345"),
            "GET /rest/api/content/12345/child/page?limit=250"
        );
        v1!(
            s,
            c,
            c.get_children_of("12345", "page"),
            "GET /rest/api/content/12345/child/page?limit=250"
        );
        v1!(
            s,
            c,
            c.get_space_roots("SPACE"),
            "GET /rest/api/space/SPACE/content/page?depth=root&limit=250"
        );
        v1!(
            s,
            c,
            c.list_spaces(&[], None, None, None, 10),
            "GET /rest/api/space?limit=10&expand=homepage"
        );
        v1!(
            s,
            c,
            c.get_space("SPACE"),
            "GET /rest/api/space/SPACE?expand=description.plain,homepage,metadata.labels"
        );
        v1!(
            s,
            c,
            c.list_space_pages_by_key("SPACE", None, None, None, 10),
            "GET /rest/api/space/SPACE/content/page?depth=all&expand=history,ancestors&limit=10"
        );
        v1!(
            s,
            c,
            c.get_metadata_of(Page, "12345"),
            "GET /rest/api/content/12345?expand=version"
        );
        v1!(
            s,
            c,
            c.list_versions_of(Page, "12345", Some(&SinceFilter::Version(1)), 5),
            "GET /rest/api/content/12345?expand=version"
        );
    }

    #[tokio::test]
    async fn moves_and_copies_are_refused() {
        let s = MockServer::start().await;
        let destination = CopyDestination::ParentPage("2".to_string());
        refused!(
            s,
            |c| c.move_page("12345", "2", MovePosition::Append, CrossSpaceMove::Allow),
            CloudOnly
        );
        refused!(
            s,
            |c| c.copy_page("12345", &destination, "Copy", CopyOptions::default()),
            CloudOnly
        );
        refused!(
            s,
            |c| c.copy_page_hierarchy(
                "12345",
                "2",
                CopyOptions::default(),
                &TitleOptions {
                    prefix: Some("Copy of ".to_string()),
                    replace: None
                }
            ),
            CloudOnly
        );
        refused!(
            s,
            |c| c.wait_for_long_task("t1", std::time::Duration::ZERO, std::time::Duration::ZERO),
            ResponseShape
        );
    }

    #[tokio::test]
    async fn long_task_status_routes_to_v1() {
        let s = MockServer::start().await;
        v1!(s, c, c.get_long_task("t1"), "GET /rest/api/longtask/t1");
    }

    #[tokio::test]
    async fn restrictions_and_groups_are_refused() {
        let s = MockServer::start().await;
        let restriction = cloud(&s)
            .resolve_restriction("12345", "read", Some("000000000000000000000abc"), None)
            .await
            .unwrap();
        refused!(
            s,
            |c| c.get_content_restrictions("12345", RestrictionReadOptions::default()),
            CloudOnly
        );
        refused!(
            s,
            |c| c.resolve_restriction("12345", "read", Some("abc"), None),
            CloudOnly,
            quiet
        );
        refused!(s, |c| c.grant_restriction(&restriction), CloudOnly);
        refused!(s, |c| c.revoke_restriction(&restriction), CloudOnly);
        refused!(s, |c| c.search_groups("team", 10), CloudOnly);
        refused!(
            s,
            |c| c.list_watchers(WatchTarget::Space("SPACE"), WatcherListOptions::default()),
            ResponseShape
        );
        refused!(
            s,
            |c| c.list_watchers(WatchTarget::Content("12345"), WatcherListOptions::default()),
            ResponseShape
        );
        refused!(s, |c| c.get_group_by_id("g1"), CloudOnly);
    }

    #[tokio::test]
    async fn content_access_is_refused() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"state": "OPEN"})),
            )
            .mount(&s)
            .await;
        let target = cloud(&s).find_access_target("12345").await.unwrap();
        let user = crate::atlassian::confluence_api::RestrictionSubject::User("abc".to_string());
        refused!(s, |c| c.find_access_target("12345"), CloudOnly);
        refused!(s, |c| c.get_content_access("12345"), CloudOnly);
        refused!(
            s,
            |c| c.read_subject_access("12345", None, Some("000000000000000000000abc"), None),
            CloudOnly
        );
        refused!(
            s,
            |c| c.set_general_access(&target, GeneralAccess::Open),
            CloudOnly
        );
        refused!(s, |c| c.grant_access(&target, &user, "read"), CloudOnly);
        refused!(s, |c| c.revoke_access(&target, &user), CloudOnly);
        refused!(
            s,
            |c| c.get_permissions(
                &crate::atlassian::confluence_api::ConfluencePermissionTarget::Content(
                    "12345".to_string()
                ),
                &[]
            ),
            CloudOnly
        );
    }

    #[tokio::test]
    async fn comments_are_refused() {
        let s = MockServer::start().await;
        let body = adf();
        let anchor = InlineAnchor {
            text: "text".to_string(),
            match_index: 0,
            match_count: 1,
        };
        refused!(s, |c| c.get_page_comments("12345"), RichText);
        refused!(
            s,
            |c| c.content(Page).get_inline_comments("12345"),
            RichText
        );
        refused!(
            s,
            |c| c.get_comment_replies("c1", CommentKind::Footer),
            RichText
        );
        refused!(s, |c| c.add_comment_to(Page, "12345", &body), RichText);
        refused!(
            s,
            |c| c.add_inline_comment_to(Page, "12345", &body, &anchor),
            RichText
        );
        refused!(
            s,
            |c| c.add_comment_reply("c1", CommentKind::Footer, &body),
            RichText
        );
        refused!(
            s,
            |c| c.update_page_comment("c1", CommentKind::Footer, &body, None),
            RichText
        );
        refused!(s, |c| c.set_inline_comment_resolved("c1", true), CloudOnly);
        refused!(
            s,
            |c| c.resolve_anchor_in(Page, "12345", "text", None),
            RichText
        );
    }

    #[tokio::test]
    async fn deletes_blog_listings_and_attachments_route_to_v1() {
        let s = MockServer::start().await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let attachment = attachment(&s);
        v1!(
            s,
            c,
            c.list_blog_posts_by_key(Some("SPACE"), None, None, None, 10),
            "GET /rest/api/content?type=blogpost&expand=space,history&limit=10&spaceKey=SPACE"
        );
        v1!(
            s,
            c,
            c.plan_removal(Page, "12345", true, false),
            "GET /rest/api/content/12345?status=any&expand=version"
        );
        v1!(
            s,
            c,
            c.delete_page("12345", false),
            "GET /rest/api/content/12345?status=any&expand=version"
        );
        v1!(
            s,
            c,
            c.send_removal(Page, "12345", ContentRemoval::Purge, None),
            "DELETE /rest/api/content/12345?status=trashed"
        );
        v1!(
            s,
            c,
            c.removal_subject(BlogPost, "12345"),
            "GET /rest/api/content/12345?status=any&expand=version"
        );
        v1!(
            s,
            c,
            c.delete_page_comment("c1", CommentKind::Footer, OnReplies::Orphan),
            "GET /rest/api/content/c1?expand=body.storage"
        );
        v1!(
            s,
            c,
            c.upload_attachment("12345", file.path(), Some("a.txt"), None, false),
            "GET /rest/api/content/12345/child/attachment?limit=250&expand=version,container"
        );
        v1!(
            s,
            c,
            c.update_attachment("12345", "att1", file.path(), Some("a.txt"), None, false),
            "GET /rest/api/content/att1?expand=version,container"
        );
        v1!(
            s,
            c,
            c.list_attachments("12345", None, 10),
            "GET /rest/api/content/12345/child/attachment?limit=10&expand=version,container"
        );
        v1!(
            s,
            c,
            c.list_attachments_of(BlogPost, "12345", None, 10),
            "GET /rest/api/content/12345/child/attachment?limit=10&expand=version,container"
        );
        v1!(
            s,
            c,
            c.delete_attachment("att1", false),
            "GET /rest/api/content/att1?status=any"
        );
        v1!(
            s,
            c,
            c.get_attachment("att1"),
            "GET /rest/api/content/att1?expand=version,container"
        );
        v1!(
            s,
            c,
            c.download_attachment_bytes(&attachment),
            "GET /wiki/download/a.txt"
        );
        v1!(
            s,
            c,
            c.download_attachment("att1"),
            "GET /rest/api/content/att1?expand=version,container"
        );
    }

    #[tokio::test]
    async fn tasks_and_folders_are_refused() {
        let s = MockServer::start().await;
        let folder = NewFolder {
            space_key: "SPACE".to_string(),
            space_id: "1".to_string(),
            title: "Folder".to_string(),
            parent_id: None,
        };
        let query = TaskQuery::default();
        refused!(s, |c| c.current_account_id(), AccountIds);
        refused!(s, |c| c.resolve_task_query(&query), CloudOnly, quiet);
        refused!(
            s,
            |c| c.list_tasks(&TaskFilter::default(), None, 10),
            CloudOnly
        );
        refused!(s, |c| c.get_task("1"), CloudOnly);
        refused!(
            s,
            |c| c.update_task_status("1", TaskStatus::Complete),
            CloudOnly
        );
        refused!(
            s,
            |c| c.set_task_status("1", TaskStatus::Complete),
            CloudOnly
        );
        refused!(
            s,
            |c| c.check_new_folder("SPACE", "Folder", None),
            CloudOnly
        );
        refused!(s, |c| c.create_folder(&folder), CloudOnly);
        refused!(s, |c| c.get_folder("f1"), CloudOnly);
        refused!(s, |c| c.plan_folder_delete("f1"), CloudOnly);
        refused!(s, |c| c.delete_folder("f1"), CloudOnly);
        refused!(s, |c| c.plan_folder_restore("f1"), CloudOnly);
        refused!(s, |c| c.restore_folder("f1"), CloudOnly);
        refused!(s, |c| c.plan_attachment_restore("att-1"), V1Form);
        refused!(s, |c| c.restore_attachment("att-1"), V1Form);
        let subtree_plan = crate::atlassian::confluence_api::SubtreeDeletePlan {
            root: crate::atlassian::confluence_api::SubtreeNode {
                id: "1".to_string(),
                kind: crate::atlassian::confluence_api::SubtreeKind::Page,
                title: "Root".to_string(),
                parent_id: None,
                children: Vec::new(),
            },
            root_status: "current".to_string(),
            parent: None,
            space_key: None,
        };
        refused!(
            s,
            |c| c.plan_subtree_delete("1", crate::atlassian::confluence_api::SUBTREE_CLI),
            CloudOnly
        );
        refused!(
            s,
            |c| c.apply_subtree_delete(
                &subtree_plan,
                None,
                crate::atlassian::confluence_api::SUBTREE_CLI
            ),
            CloudOnly
        );

        let new_space = crate::atlassian::confluence_api::NewSpace {
            key: "SPACE".to_string(),
            name: "Space".to_string(),
            description: None,
            private: false,
        };
        let saved_space = crate::atlassian::confluence_types::SavedSpace {
            space: crate::atlassian::confluence_types::ConfluenceSpace {
                id: "1".to_string(),
                key: "SPACE".to_string(),
                name: "Space".to_string(),
                type_: "global".to_string(),
                status: "current".to_string(),
                homepage_id: None,
            },
            description: None,
            url: None,
        };
        let update_plan = crate::atlassian::confluence_api::SpaceUpdatePlan {
            current: saved_space.clone(),
            merged: saved_space.clone(),
            unchanged: false,
        };
        let delete_plan = crate::atlassian::confluence_api::SpaceDeletePlan { space: saved_space };
        let update_input = crate::atlassian::confluence_api::SpaceUpdateInput {
            name: Some("Renamed".to_string()),
            ..Default::default()
        };
        refused!(
            s,
            |c| c.check_new_space("SPACE", "Space", None, false),
            V1Form
        );
        refused!(s, |c| c.create_space(&new_space), V1Form);
        refused!(
            s,
            |c| c.plan_space_update("SPACE", &update_input, false),
            ResponseShape
        );
        refused!(s, |c| c.send_space_update(&update_plan), ResponseShape);
        refused!(s, |c| c.plan_space_delete("SPACE"), ResponseShape);
        refused!(s, |c| c.send_space_delete(&delete_plan), ResponseShape);
        let prop_entity =
            crate::atlassian::confluence_api::ConfluencePropertyEntity::Page("123".into());
        let prop_val = serde_json::json!({"ok": true});
        refused!(s, |c| c.list_properties(&prop_entity, None, 10), V1Form);
        refused!(s, |c| c.get_property(&prop_entity, "k"), V1Form);
        refused!(
            s,
            |c| c.plan_set_property(&prop_entity, "k", &prop_val, None),
            V1Form
        );
        refused!(
            s,
            |c| c.set_property(&prop_entity, "k", &prop_val, None),
            V1Form
        );
        refused!(s, |c| c.plan_delete_property(&prop_entity, "k"), V1Form);
        refused!(s, |c| c.delete_property(&prop_entity, "k"), V1Form);
    }

    #[tokio::test]
    async fn user_searches_are_refused() {
        let s = MockServer::start().await;
        let cloud = AtlassianClient::new(&s.uri(), "user@example.com", "token").unwrap();
        let pat = pat_client(&s);
        for (client, refused) in [(&pat, true), (&cloud, false)] {
            s.reset().await;
            let found = refusal(&client.search_confluence_users("al", 10).await);
            assert_eq!(found.map(|r| r.gap), refused.then_some(CloudOnly));
            assert_eq!(sent(&s).await.is_empty(), refused);
        }
    }

    #[tokio::test]
    async fn searches_and_user_look_ups_route_by_auth_mode() {
        let s = MockServer::start().await;
        let id = "0123456789abcdef01234567";
        let cloud = AtlassianClient::new(&s.uri(), "user@example.com", "token").unwrap();
        for (client, search, user) in [
            (
                &cloud,
                "GET /wiki/rest/api/search?cql=type%3Dpage&limit=10\
                 &excerpt=highlight_unescaped\
                 &expand=content.space%2Ccontent.ancestors%2Ccontent.container"
                    .to_string(),
                format!("GET /wiki/rest/api/user?accountId={id}"),
            ),
            (
                &pat_client(&s),
                "GET /rest/api/search?cql=type%3Dpage&limit=10&excerpt=highlight\
                 &expand=content.space%2Ccontent.ancestors%2Ccontent.container"
                    .to_string(),
                format!("GET /rest/api/user?username={id}"),
            ),
        ] {
            s.reset().await;
            let result = client
                .search_confluence("type=page", 10, SearchExcerpt::Highlight)
                .await;
            assert_eq!(refusal(&result), None);
            client.get_confluence_user(id).await.unwrap();
            assert_eq!(sent(&s).await, vec![search, user]);
        }
    }
}
