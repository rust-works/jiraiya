//! Like counts and liker account IDs for Confluence Cloud content
//! (rust-works/jiraiya#475).
//!
//! Confluence Cloud REST API v2 endpoints:
//!
//! - Page: `/wiki/api/v2/pages/{id}/likes/count` and `.../likes/users`
//! - Blog post: `/wiki/api/v2/blogposts/{id}/likes/count` and `.../likes/users`
//! - Footer comment: `/wiki/api/v2/footer-comments/{id}/likes/count` and `.../likes/users`
//! - Inline comment: `/wiki/api/v2/inline-comments/{id}/likes/count` and `.../likes/users`
//!
//! Atlassian publishes only read endpoints for likes in Confluence Cloud REST
//! API v2; liking or unliking content is not exposed by the public API.
//! Confluence Server and Data Center are not supported and are refused before
//! any request is sent.

use std::fmt;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{ConfluenceApi, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::request_url::{confluence_next_url, path_segment};

/// Default maximum number of liker account IDs returned by
/// [`ConfluenceApi::get_like_users`] and [`ConfluenceApi::get_likes`].
pub const DEFAULT_LIKES_LIMIT: usize = 25;

/// Maximum page size accepted by Confluence Cloud REST API v2 like-user
/// listings.
const MAX_LIKES_PAGE_SIZE: usize = 250;

/// Helper for `#[serde(skip_serializing_if = "is_false")]`.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Which kind of Confluence content likes are read for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub enum ConfluenceLikeTargetKind {
    /// A Confluence page (`/wiki/api/v2/pages/{id}/likes/...`).
    #[default]
    #[serde(rename = "page")]
    Page,
    /// A Confluence blog post (`/wiki/api/v2/blogposts/{id}/likes/...`).
    #[serde(rename = "blogpost")]
    BlogPost,
    /// A Confluence footer comment (`/wiki/api/v2/footer-comments/{id}/likes/...`).
    #[serde(rename = "footer-comment")]
    FooterComment,
    /// A Confluence inline comment (`/wiki/api/v2/inline-comments/{id}/likes/...`).
    #[serde(rename = "inline-comment")]
    InlineComment,
}

impl ConfluenceLikeTargetKind {
    /// The Confluence v2 REST API collection segment for this content kind.
    #[must_use]
    pub const fn path_segment(self) -> &'static str {
        match self {
            Self::Page => "pages",
            Self::BlogPost => "blogposts",
            Self::FooterComment => "footer-comments",
            Self::InlineComment => "inline-comments",
        }
    }

    /// Human-readable singular noun used in CLI messages and errors.
    #[must_use]
    pub const fn display_noun(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::BlogPost => "blog post",
            Self::FooterComment => "footer comment",
            Self::InlineComment => "inline comment",
        }
    }
}

impl fmt::Display for ConfluenceLikeTargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_noun())
    }
}

/// Like count and (when requested) liker account IDs for a piece of Confluence
/// content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfluenceLikes {
    /// Content ID (page, blog post, footer comment, or inline comment).
    pub id: String,
    /// Content kind (`page`, `blogpost`, `footer-comment`, or `inline-comment`).
    #[serde(rename = "type")]
    pub target_type: ConfluenceLikeTargetKind,
    /// Total number of likes reported by Confluence.
    pub count: u64,
    /// Atlassian account IDs of users who liked the content; omitted when only
    /// the count was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub users: Option<Vec<String>>,
    /// `true` when Confluence had more liker account IDs than the requested
    /// limit.
    #[serde(skip_serializing_if = "is_false")]
    pub has_more: bool,
}

/// Wire response for `GET /wiki/api/v2/{kind}/{id}/likes/count`.
#[derive(Deserialize)]
struct LikeCountResponse {
    /// Required so a malformed body fails to parse instead of reading as zero.
    count: u64,
}

/// One entry in `results` of `GET /wiki/api/v2/{kind}/{id}/likes/users`.
///
/// Atlassian's v2 schema wraps each ID in `{"accountId": "..."}`, and some
/// documentation snippets show plain strings; accepting both keeps parsing
/// resilient without changing the output shape.
#[derive(Deserialize)]
#[serde(untagged)]
enum LikeUserEntry {
    /// Object form `{"accountId": "..."}`.
    Object {
        /// Atlassian account ID.
        #[serde(rename = "accountId")]
        account_id: String,
    },
    /// Bare string account ID form.
    String(String),
}

impl LikeUserEntry {
    /// Extracts the account ID string.
    fn into_account_id(self) -> String {
        match self {
            Self::Object { account_id } | Self::String(account_id) => account_id,
        }
    }
}

/// Pagination links on a v2 like-users response.
#[derive(Debug, Deserialize)]
struct LikeUsersLinks {
    /// Relative or absolute URL for the next page, if any.
    #[serde(default)]
    next: Option<String>,
}

/// Wire response for `GET /wiki/api/v2/{kind}/{id}/likes/users`.
#[derive(Deserialize)]
struct LikeUsersResponse {
    /// Account ID entries returned on this page.
    #[serde(default)]
    results: Vec<LikeUserEntry>,
    /// Pagination links.
    #[serde(rename = "_links", default)]
    links: Option<LikeUsersLinks>,
}

impl ConfluenceApi {
    /// Builds `/wiki/api/v2/{segment}/{id}/likes/{leaf}` after refusing
    /// Server/Data Center clients and validating `id` as a path segment.
    fn likes_url(&self, kind: ConfluenceLikeTargetKind, id: &str, leaf: &str) -> Result<String> {
        self.require_cloud("Reading Confluence likes", Gap::CloudOnly)?;
        let safe_id = path_segment("content ID", id)?;
        Ok(format!(
            "{}/wiki/api/v2/{}/{safe_id}/likes/{leaf}",
            self.client.instance_url(),
            kind.path_segment()
        ))
    }

    /// Reads the total like count for a Confluence page, blog post, footer
    /// comment, or inline comment.
    ///
    /// `GET /wiki/api/v2/{pages|blogposts|footer-comments|inline-comments}/{id}/likes/count`.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid content IDs, or if the HTTP
    /// request or JSON response fails.
    pub async fn get_like_count(&self, kind: ConfluenceLikeTargetKind, id: &str) -> Result<u64> {
        let url = self.likes_url(kind, id, "count")?;
        let failed = || format!("Failed to read like count for {kind} {id}");
        let response = self.client.get_json(&url).await.with_context(failed)?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(failed)?;
        let body: LikeCountResponse =
            AtlassianClient::parse_json(response, "Failed to parse Confluence like count response")
                .await?;
        Ok(body.count)
    }

    /// Reads the Atlassian account IDs of users who liked a Confluence page,
    /// blog post, footer comment, or inline comment, following cursor
    /// pagination up to `limit` entries (`0` fetches all pages).
    ///
    /// `GET /wiki/api/v2/{pages|blogposts|footer-comments|inline-comments}/{id}/likes/users`.
    ///
    /// Returns `(account_ids, has_more)`.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid content IDs, or if an HTTP
    /// request or JSON response fails.
    pub async fn get_like_users(
        &self,
        kind: ConfluenceLikeTargetKind,
        id: &str,
        limit: usize,
    ) -> Result<(Vec<String>, bool)> {
        let base_url = self.likes_url(kind, id, "users")?;
        let failed = || format!("Failed to read like users for {kind} {id}");
        let page_size = if limit == 0 {
            MAX_LIKES_PAGE_SIZE
        } else {
            limit.min(MAX_LIKES_PAGE_SIZE)
        };

        let mut users = Vec::new();
        let mut next_url = Some(format!("{base_url}?limit={page_size}"));
        let mut has_more = false;

        while let Some(url) = next_url {
            let response = self.client.get_json(&url).await.with_context(failed)?;
            let response = AtlassianClient::ensure_success(response)
                .await
                .with_context(failed)?;
            let page: LikeUsersResponse = AtlassianClient::parse_json(
                response,
                "Failed to parse Confluence like users response",
            )
            .await?;

            let mut page_users: Vec<String> = page
                .results
                .into_iter()
                .map(LikeUserEntry::into_account_id)
                .collect();

            let next = page
                .links
                .and_then(|links| links.next)
                .filter(|next| !next.is_empty())
                .map(|next| confluence_next_url(self.client.instance_url(), &next));

            if limit > 0 {
                let remaining = limit.saturating_sub(users.len());
                if page_users.len() > remaining {
                    page_users.truncate(remaining);
                    users.extend(page_users);
                    has_more = true;
                    break;
                }
                users.extend(page_users);
                if users.len() >= limit {
                    has_more = next.is_some();
                    break;
                }
            } else {
                users.extend(page_users);
            }

            next_url = next.filter(|candidate| candidate != &url);
        }

        Ok((users, has_more))
    }

    /// Reads the like count and (when `include_users` is `true` and `count > 0`)
    /// the liker account IDs for a Confluence page, blog post, footer comment,
    /// or inline comment.
    ///
    /// When `count == 0`, `/likes/users` is not called.
    ///
    /// # Errors
    ///
    /// Fails on Server/Data Center, on invalid content IDs, or if an HTTP
    /// request or JSON response fails.
    pub async fn get_likes(
        &self,
        kind: ConfluenceLikeTargetKind,
        id: &str,
        include_users: bool,
        limit: usize,
    ) -> Result<ConfluenceLikes> {
        let count = self.get_like_count(kind, id).await?;
        let (users, has_more) = if !include_users {
            (None, false)
        } else if count == 0 {
            (Some(Vec::new()), false)
        } else {
            let (list, more) = self.get_like_users(kind, id, limit).await?;
            (Some(list), more)
        };
        Ok(ConfluenceLikes {
            id: id.to_string(),
            target_type: kind,
            count,
            users,
            has_more,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn api() -> (MockServer, ConfluenceApi) {
        let server = MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    #[test]
    fn target_kind_display_and_path_segments() {
        let cases = [
            (ConfluenceLikeTargetKind::Page, "pages", "page"),
            (ConfluenceLikeTargetKind::BlogPost, "blogposts", "blog post"),
            (
                ConfluenceLikeTargetKind::FooterComment,
                "footer-comments",
                "footer comment",
            ),
            (
                ConfluenceLikeTargetKind::InlineComment,
                "inline-comments",
                "inline comment",
            ),
        ];
        for (kind, segment, noun) in cases {
            assert_eq!(kind.path_segment(), segment);
            assert_eq!(kind.display_noun(), noun);
            assert_eq!(kind.to_string(), noun);
        }
    }

    #[tokio::test]
    async fn get_likes_reads_count_and_users_for_all_four_target_kinds() {
        let (server, api) = api().await;
        for (kind, segment) in [
            (ConfluenceLikeTargetKind::Page, "pages"),
            (ConfluenceLikeTargetKind::BlogPost, "blogposts"),
            (ConfluenceLikeTargetKind::FooterComment, "footer-comments"),
            (ConfluenceLikeTargetKind::InlineComment, "inline-comments"),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/{segment}/42/likes/count")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 2})))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/{segment}/42/likes/users")))
                .and(query_param("limit", "25"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "results": [
                        {"accountId": "acc-1"},
                        "acc-2"
                    ]
                })))
                .expect(1)
                .mount(&server)
                .await;

            let likes = api
                .get_likes(kind, "42", true, DEFAULT_LIKES_LIMIT)
                .await
                .unwrap();
            assert_eq!(likes.id, "42");
            assert_eq!(likes.target_type, kind);
            assert_eq!(likes.count, 2);
            assert_eq!(
                likes.users,
                Some(vec!["acc-1".to_string(), "acc-2".to_string()])
            );
            assert!(!likes.has_more);
        }
    }

    #[tokio::test]
    async fn get_likes_skips_users_endpoint_when_count_is_zero_or_count_only() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/10/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 0})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/11/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 5})))
            .expect(1)
            .mount(&server)
            .await;

        let zero = api
            .get_likes(ConfluenceLikeTargetKind::Page, "10", true, 25)
            .await
            .unwrap();
        assert_eq!(zero.count, 0);
        assert_eq!(zero.users, Some(Vec::new()));
        assert!(!zero.has_more);

        let count_only = api
            .get_likes(ConfluenceLikeTargetKind::Page, "11", false, 25)
            .await
            .unwrap();
        assert_eq!(count_only.count, 5);
        assert_eq!(count_only.users, None);
        assert!(!count_only.has_more);

        let paths: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "/wiki/api/v2/pages/10/likes/count",
                "/wiki/api/v2/pages/11/likes/count",
            ]
        );
    }

    #[tokio::test]
    async fn get_like_users_follows_cursor_pagination_for_unlimited_and_capped_limits() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/99/likes/users"))
            .and(query_param("limit", "250"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"accountId": "u1"}, {"accountId": "u2"}],
                "_links": {"next": "/wiki/api/v2/pages/99/likes/users?cursor=c2"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/99/likes/users"))
            .and(query_param("cursor", "c2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"accountId": "u3"}],
                "_links": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (all, has_more) = api
            .get_like_users(ConfluenceLikeTargetKind::Page, "99", 0)
            .await
            .unwrap();
        assert_eq!(all, ["u1", "u2", "u3"]);
        assert!(!has_more);

        // Capped mid-page: server returns 3 items when limit is 2 -> truncates and sets has_more.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/likes/users"))
            .and(query_param("limit", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"accountId": "a1"}, {"accountId": "a2"}, {"accountId": "a3"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let (capped, more) = api
            .get_like_users(ConfluenceLikeTargetKind::Page, "100", 2)
            .await
            .unwrap();
        assert_eq!(capped, ["a1", "a2"]);
        assert!(more);

        // Capped at exact page boundary with `_links.next` -> sets has_more without fetching page 2.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/101/likes/users"))
            .and(query_param("limit", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"accountId": "b1"}, {"accountId": "b2"}],
                "_links": {"next": "/wiki/api/v2/pages/101/likes/users?cursor=more"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let (exact, more) = api
            .get_like_users(ConfluenceLikeTargetKind::Page, "101", 2)
            .await
            .unwrap();
        assert_eq!(exact, ["b1", "b2"]);
        assert!(more);
    }

    #[tokio::test]
    async fn server_dc_and_invalid_ids_are_refused_before_any_request() {
        let server = MockServer::start().await;
        let pat_client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        )
        .unwrap();
        let pat_api = ConfluenceApi::new(pat_client);
        let err = pat_api
            .get_likes(ConfluenceLikeTargetKind::Page, "123", true, 25)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Cloud"), "{err:#}");

        let cloud_client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let cloud_api = ConfluenceApi::new(cloud_client);
        cloud_api
            .get_like_count(ConfluenceLikeTargetKind::Page, "../123")
            .await
            .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn malformed_or_error_responses_fail_cleanly() {
        let (server, api) = api().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 1})))
            .mount(&server)
            .await;
        let err = api
            .get_like_count(ConfluenceLikeTargetKind::Page, "1")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Failed to parse"), "{err:#}");

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/2/likes/count"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;
        let err = api
            .get_like_count(ConfluenceLikeTargetKind::Page, "2")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read like count for page 2"),
            "{err:#}"
        );

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/3/likes/users"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = api
            .get_like_users(ConfluenceLikeTargetKind::Page, "3", 25)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read like users for page 3"),
            "{err:#}"
        );
    }
}
