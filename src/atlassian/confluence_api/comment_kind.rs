//! Says why a comment ID is not the comment a command asked for
//! (rust-works/jiraiya#496).
//!
//! Cloud's v2 API serves footer and inline comments at their own endpoints.
//! Given the ID of the other kind, a read answers 404 and a listing of its
//! replies answers 200 with none (a delete is reported to go through all the
//! same, so [`ConfluenceApi::delete_page_comment`] reads before it sends). A
//! command that finds nothing on its kind's endpoint therefore reads the other
//! one, to say whether the ID is the other kind's or no comment's at all.

use anyhow::{anyhow, Result};
use serde_json::Value;
use tracing::debug;

use super::{is_not_found, ConfluenceApi};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{CommentKind, ConfluenceComment, ConfluenceContentType};
use crate::atlassian::delete_target::missing_target_of;
use crate::atlassian::error::AtlassianError;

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
pub(super) fn holder(value: &Value) -> String {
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

/// Whether an API error is a rejected request, which the listing of a missing
/// comment's replies is, among other things.
fn is_bad_request(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, .. })
    )
}

/// `err`, a failed read of comment `comment_id` as the other kind, after
/// `kind` had none of that ID: which kind it is, if any, is not known.
fn unchecked(err: anyhow::Error, comment_id: &str, kind: CommentKind, done: &str) -> anyhow::Error {
    err.context(format!(
        "Comment {comment_id} was not found as {} comment, and reading it as {} comment failed, \
         so nothing was {done}",
        article(kind),
        article(other_kind(kind))
    ))
}

impl ConfluenceApi {
    /// Reads comment `comment_id` on `kind`'s v2 endpoint, as JSON.
    pub(super) async fn read_comment(&self, comment_id: &str, kind: CommentKind) -> Result<Value> {
        self.read_comment_at(&self.comment_url(comment_id, kind)?)
            .await
    }

    /// [`Self::read_comment`] with the comment's body, as ADF.
    pub(super) async fn read_comment_with_body(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<Value> {
        let url = format!(
            "{}?body-format=atlas_doc_format",
            self.comment_url(comment_id, kind)?
        );
        self.read_comment_at(&url).await
    }

    /// The comment at `url`, as JSON.
    async fn read_comment_at(&self, url: &str) -> Result<Value> {
        let response = self.client.get_json(url).await?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence comment",
        )
        .await
    }

    /// The error for comment `comment_id`, which `not_found` (a 404) says is
    /// no `kind` comment: it is of the other kind, or it does not exist. `done`
    /// completes "nothing was ...". A read as the other kind that fails other
    /// than with a 404 is the cause instead.
    pub(super) async fn comment_not_of_kind(
        &self,
        not_found: anyhow::Error,
        comment_id: &str,
        kind: CommentKind,
        done: &str,
    ) -> anyhow::Error {
        let other = other_kind(kind);
        match self.read_comment(comment_id, other).await {
            Ok(_) => anyhow!(
                "Comment {comment_id} is {} comment, not {} comment, so nothing was {done}; give \
                 its kind as {other}",
                article(other),
                article(kind)
            ),
            Err(err) if is_not_found(&err) => {
                missing_target_of(not_found, &format!("{kind} comment {comment_id}"), done)
            }
            Err(err) => unchecked(err, comment_id, kind, done),
        }
    }

    /// [`Self::comment_not_of_kind`] for a command that takes inline comments
    /// only, and so no kind. `only` says what only they do, such as
    /// `can be resolved`.
    pub(super) async fn comment_not_inline(
        &self,
        not_found: anyhow::Error,
        comment_id: &str,
        only: &str,
    ) -> anyhow::Error {
        match self.read_comment(comment_id, CommentKind::Footer).await {
            Ok(_) => anyhow!(
                "Comment {comment_id} is a footer comment, and only inline comments {only}, so \
                 nothing was changed"
            ),
            Err(err) if is_not_found(&err) => missing_target_of(
                not_found,
                &format!("inline comment {comment_id}"),
                "changed",
            ),
            Err(err) => unchecked(err, comment_id, CommentKind::Inline, "changed"),
        }
    }

    /// Why comment `comment_id` is not among the inline comments listed on page
    /// or blog post `id`, for the command that moves its anchor: it is a
    /// footer comment, a reply, or on something else. When none of that can be
    /// told, only that it was not found there.
    pub(crate) async fn unlisted_inline_comment(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        comment_id: &str,
    ) -> anyhow::Error {
        let unlisted = || anyhow!("inline comment {comment_id} not found on {content_type} {id}");
        match self.read_comment(comment_id, CommentKind::Inline).await {
            Ok(comment) => {
                let held = holder(&comment);
                if let Some(parent) = comment["parentCommentId"].as_str() {
                    // What it is on is named, since that may not be `id`.
                    return anyhow!(
                        "Comment {comment_id} is a reply{held}, and only the comment that starts \
                         a thread has an anchor to move, so nothing was changed. Use comment \
                         {parent}"
                    );
                }
                if held.is_empty() || held == format!(" on {content_type} {id}") {
                    unlisted()
                } else {
                    anyhow!(
                        "Inline comment {comment_id} is{held}, not {content_type} {id}, so \
                         nothing was changed"
                    )
                }
            }
            Err(err) if is_not_found(&err) => {
                match self.read_comment(comment_id, CommentKind::Footer).await {
                    Ok(_) => anyhow!(
                        "Comment {comment_id} is a footer comment, and only inline comments have \
                         an anchor to move, so nothing was changed"
                    ),
                    Err(err) => {
                        debug!(error = %err, "No footer comment explains the missing one");
                        unlisted()
                    }
                }
            }
            Err(err) => {
                debug!(error = %err, "Could not read the comment that was not listed");
                unlisted()
            }
        }
    }

    /// Whether `failed`, a request about the listed comment `comment_id`,
    /// failed because the comment has since been deleted. Cloud answers 400
    /// for the replies of a comment that does not exist, as it does for other
    /// mistakes, and 404 for its versions (rust-works/jiraiya#573). Neither is
    /// taken at its word: the comment is read, and only a 404 for that says it
    /// is gone. A 404 is also what losing sight of the whole thread or page
    /// gives, so `around`, the thread or listing the comment is in, must
    /// still be readable. Otherwise `failed` stands.
    pub(super) async fn deleted_since_listed(
        &self,
        failed: &anyhow::Error,
        comment_id: &str,
        kind: CommentKind,
        around: &str,
    ) -> bool {
        if !is_not_found(failed) && !is_bad_request(failed) {
            return false;
        }
        match self.read_comment(comment_id, kind).await {
            Err(err) if is_not_found(&err) => {}
            Ok(_) => return false,
            Err(err) => {
                debug!(error = %err, comment_id, "Could not tell whether the comment was deleted");
                return false;
            }
        }
        match self.check_readable(around).await {
            Ok(()) => true,
            Err(err) => {
                debug!(error = %err, comment_id, "What the missing comment is in cannot be read");
                false
            }
        }
    }

    /// Fails unless a `GET` of `url` succeeds.
    async fn check_readable(&self, url: &str) -> Result<()> {
        AtlassianClient::ensure_success(self.client.get_json(url).await?).await?;
        Ok(())
    }

    /// Checks a listing of replies that gave none, or failed as that of a
    /// missing comment does: Confluence lists no replies for a comment of the
    /// other kind. `listed` stands when `comment_id` is a `kind` comment, or
    /// when it failed for another reason.
    pub(super) async fn check_no_replies(
        &self,
        comment_id: &str,
        kind: CommentKind,
        listed: Result<Vec<ConfluenceComment>>,
    ) -> Result<Vec<ConfluenceComment>> {
        if let Err(err) = &listed {
            if !is_not_found(err) && !is_bad_request(err) {
                return listed;
            }
        }
        match self.read_comment(comment_id, kind).await {
            Ok(_) => listed,
            Err(err) if is_not_found(&err) => Err(self
                .comment_not_of_kind(err, comment_id, kind, "listed")
                .await),
            // The listing's own failure comes first.
            Err(err) => listed.and(Err(err)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf_validated::ValidatedAdfDocument;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    async fn answer(server: &MockServer, route: &str, status: u16, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Every request sent, as `METHOD path`.
    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    const FOOTER: &str = "/wiki/api/v2/footer-comments/5";
    const INLINE: &str = "/wiki/api/v2/inline-comments/5";

    #[test]
    fn a_value_without_a_holder_names_none() {
        assert_eq!(holder(&json!({"pageId": ""})), "");
        assert_eq!(holder(&json!({"blogPostId": "9"})), " on blog post 9");
    }

    #[tokio::test]
    async fn an_edit_of_the_other_kind_is_refused_and_not_sent() {
        let server = MockServer::start().await;
        answer(&server, INLINE, 200, json!({"id": "5"})).await;
        let err = api(&server)
            .update_page_comment(
                "5",
                CommentKind::Footer,
                &ValidatedAdfDocument::empty(),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 is an inline comment, not a footer comment, so nothing was changed; give \
             its kind as inline"
        );
        assert_eq!(
            sent(&server).await,
            [format!("GET {FOOTER}"), format!("GET {INLINE}")]
        );
    }

    #[tokio::test]
    async fn an_edit_of_a_missing_comment_says_so() {
        let server = MockServer::start().await;
        let err = api(&server)
            .update_page_comment(
                "5",
                CommentKind::Inline,
                &ValidatedAdfDocument::empty(),
                Some(1),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Inline comment 5 does not exist, or you cannot see it, so nothing was changed"
        );
        // Confluence's own answer is kept as the cause.
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert_eq!(
            sent(&server).await,
            [format!("GET {INLINE}"), format!("GET {FOOTER}")]
        );
    }

    #[tokio::test]
    async fn an_edit_read_that_fails_otherwise_is_reported_alone() {
        let server = MockServer::start().await;
        answer(&server, FOOTER, 403, json!({})).await;
        let err = api(&server)
            .update_page_comment(
                "5",
                CommentKind::Footer,
                &ValidatedAdfDocument::empty(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
        assert_eq!(sent(&server).await, [format!("GET {FOOTER}")]);
    }

    #[tokio::test]
    async fn a_failed_read_as_the_other_kind_is_reported() {
        let server = MockServer::start().await;
        answer(&server, INLINE, 403, json!({})).await;
        let api = api(&server);
        let err = api
            .update_page_comment(
                "5",
                CommentKind::Footer,
                &ValidatedAdfDocument::empty(),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 was not found as a footer comment, and reading it as an inline comment \
             failed, so nothing was changed"
        );
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn a_reply_to_the_other_kind_or_to_nothing_is_not_posted() {
        let server = MockServer::start().await;
        answer(&server, INLINE, 200, json!({"id": "5"})).await;
        let api = api(&server);
        let adf = ValidatedAdfDocument::empty();
        let err = api
            .add_comment_reply("5", CommentKind::Footer, &adf)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 is an inline comment, not a footer comment, so nothing was posted; give \
             its kind as inline"
        );
        let err = api
            .add_comment_reply("9", CommentKind::Footer, &adf)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Footer comment 9 does not exist, or you cannot see it, so nothing was posted"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn resolving_or_reopening_a_footer_comment_is_refused() {
        let server = MockServer::start().await;
        answer(&server, FOOTER, 200, json!({"id": "5"})).await;
        let api = api(&server);
        for (resolved, done) in [(true, "resolved"), (false, "reopened")] {
            let err = api
                .set_inline_comment_resolved("5", resolved)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "Comment 5 is a footer comment, and only inline comments can be {done}, so \
                     nothing was changed"
                )
            );
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn resolving_a_missing_comment_says_so() {
        let server = MockServer::start().await;
        let err = api(&server)
            .set_inline_comment_resolved("5", true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Inline comment 5 does not exist, or you cannot see it, so nothing was changed"
        );
    }

    #[tokio::test]
    async fn a_failed_footer_read_while_resolving_is_reported() {
        let server = MockServer::start().await;
        answer(&server, FOOTER, 403, json!({})).await;
        let err = api(&server)
            .set_inline_comment_resolved("5", true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 was not found as an inline comment, and reading it as a footer comment \
             failed, so nothing was changed"
        );
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn the_replies_of_the_other_kind_are_refused_not_listed_as_none() {
        let server = MockServer::start().await;
        answer(
            &server,
            &format!("{FOOTER}/children"),
            200,
            json!({"results": []}),
        )
        .await;
        answer(&server, INLINE, 200, json!({"id": "5"})).await;
        let err = api(&server)
            .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 is an inline comment, not a footer comment, so nothing was listed; give \
             its kind as inline"
        );
    }

    /// Confluence answers 400 for the replies of an ID that is no comment.
    #[tokio::test]
    async fn the_replies_of_a_missing_comment_are_refused() {
        for status in [400, 404] {
            let server = MockServer::start().await;
            answer(&server, &format!("{FOOTER}/children"), status, json!({})).await;
            let err = api(&server)
                .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Footer comment 5 does not exist, or you cannot see it, so nothing was listed"
            );
        }
    }

    #[tokio::test]
    async fn a_comment_without_replies_lists_none() {
        let server = MockServer::start().await;
        answer(
            &server,
            &format!("{FOOTER}/children"),
            200,
            json!({"results": []}),
        )
        .await;
        answer(&server, FOOTER, 200, json!({"id": "5"})).await;
        let (replies, more) = api(&server)
            .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
            .await
            .unwrap();
        assert!(replies.is_empty() && !more);
        assert_eq!(
            sent(&server).await,
            [format!("GET {FOOTER}/children"), format!("GET {FOOTER}")]
        );
    }

    #[tokio::test]
    async fn a_listing_that_fails_otherwise_is_reported_as_it_is() {
        // A refused listing is not followed by a read of the comment.
        let server = MockServer::start().await;
        answer(&server, &format!("{FOOTER}/children"), 403, json!({})).await;
        let err = api(&server)
            .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
        assert_eq!(sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_rejected_listing_of_a_real_comment_keeps_its_error() {
        let server = MockServer::start().await;
        answer(&server, &format!("{FOOTER}/children"), 400, json!({})).await;
        answer(&server, FOOTER, 200, json!({"id": "5"})).await;
        let err = api(&server)
            .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[tokio::test]
    async fn a_failed_check_of_an_empty_listing_is_reported() {
        // After an empty listing the failed read is the error; after a failed
        // listing, the listing's own is.
        for (listing, expected) in [(200, "403"), (400, "400")] {
            let server = MockServer::start().await;
            answer(
                &server,
                &format!("{FOOTER}/children"),
                listing,
                json!({"results": []}),
            )
            .await;
            answer(&server, FOOTER, 403, json!({})).await;
            let err = api(&server)
                .get_comment_reply_tree("5", CommentKind::Footer, 0, 0)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    /// The error for comment 5, which page 456 does not list as inline.
    async fn unlisted(server: &MockServer) -> String {
        api(server)
            .unlisted_inline_comment(ConfluenceContentType::Page, "456", "5")
            .await
            .to_string()
    }

    #[tokio::test]
    async fn an_unlisted_footer_comment_is_named_as_one() {
        let server = MockServer::start().await;
        answer(&server, FOOTER, 200, json!({"id": "5"})).await;
        assert_eq!(
            unlisted(&server).await,
            "Comment 5 is a footer comment, and only inline comments have an anchor to move, so \
             nothing was changed"
        );
    }

    #[tokio::test]
    async fn an_unlisted_reply_names_the_comment_that_starts_its_thread() {
        let server = MockServer::start().await;
        answer(
            &server,
            INLINE,
            200,
            json!({"id": "5", "pageId": "456", "parentCommentId": "4"}),
        )
        .await;
        assert_eq!(
            unlisted(&server).await,
            "Comment 5 is a reply on page 456, and only the comment that starts a thread has an \
             anchor to move, so nothing was changed. Use comment 4"
        );
    }

    #[tokio::test]
    async fn an_unlisted_comment_on_something_else_says_where_it_is() {
        let server = MockServer::start().await;
        answer(&server, INLINE, 200, json!({"id": "5", "pageId": "789"})).await;
        assert_eq!(
            unlisted(&server).await,
            "Inline comment 5 is on page 789, not page 456, so nothing was changed"
        );
    }

    #[tokio::test]
    async fn an_unlisted_comment_that_cannot_be_explained_is_not_found_there() {
        let not_found = "inline comment 5 not found on page 456";
        // On the page it was asked for, with no holder, or a read that fails.
        for (status, body) in [
            (200, json!({"id": "5", "pageId": "456"})),
            (200, json!({"id": "5"})),
            (403, json!({})),
            // Neither kind.
            (404, json!({})),
        ] {
            let server = MockServer::start().await;
            answer(&server, INLINE, status, body).await;
            assert_eq!(unlisted(&server).await, not_found, "{status}");
        }
    }
}
