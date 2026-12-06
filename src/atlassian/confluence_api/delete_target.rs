//! Reads the target of a Confluence delete or removal before its dry run or
//! its confirmation prompt (rust-works/jiraiya#490), as
//! [`crate::atlassian::delete_target`] does for Jira.
//!
//! Each method names its target from what it read, or fails when it is not
//! there, before anything is changed. A comment is read again after a question
//! about deleting it, and [`CommentDeleteTarget::ensure_unchanged`] holds the
//! delete to the body asked about (rust-works/jiraiya#728).

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use super::comment_kind::holder;
use super::restrictions::content_noun;
use super::{
    is_not_found, ConfluenceApi, ContentTypeHint, ResolvedRestriction, WatchTarget, TRASHABLE_READS,
};
use crate::atlassian::adf_compare::same_document;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    CommentKind, ConfluenceContentType, ConfluenceV2ContentState, RestrictionReadOptions,
};
use crate::atlassian::delete_target::{capitalised, missing_target, missing_target_of};
use crate::atlassian::request_url::path_segment;
use crate::utils::terminal;

/// How many reply IDs a refusal or a notice names before it counts the rest.
const NAMED_REPLIES: usize = 10;

/// What a delete does with a comment that has replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnReplies {
    /// Fail. The string, if any, tells the user how to delete it regardless.
    Refuse(Option<&'static str>),
    /// Delete the comment, saying what that does to its replies.
    Orphan,
}

/// The comment a delete is about to act on, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentDeleteTarget {
    /// `footer comment 123 on page 456`.
    pub name: String,
    /// What becomes of its replies, when it has any.
    replies: Option<OrphanedReplies>,
    /// Its highlight mark, which a delete does not take out of the body
    /// (rust-works/jiraiya#683).
    mark: Option<Mark>,
    /// Its body as read, when Confluence gives it: ADF on Cloud, the storage
    /// format on Server and Data Center.
    body: Option<String>,
}

/// The highlight mark an inline comment names as its own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mark {
    /// The mark's `id`, its `annotation-id` in JFM.
    id: String,
    /// ` on page 456`, as [`holder`] gives it.
    on: String,
}

/// What Confluence does with the replies of a comment it deletes. The cases of
/// Cloud were observed there (rust-works/jiraiya#574): it deletes none of the
/// replies, and each one it moves takes the time of the delete as its creation
/// time in the v2 API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyFate<'a> {
    /// Of a top-level footer comment: they become top-level comments.
    TopLevel,
    /// Of a footer reply: they become replies to the comment it replied to,
    /// whose ID this is.
    MovedUp(&'a str),
    /// Of the comment that starts an inline thread: they become inline
    /// comments of their own, open and anchored to no text.
    Unanchored,
    /// On Server and Data Center, where none of it has been observed, and for
    /// an inline reply, which Cloud gives no replies.
    Unknown,
}

impl<'a> ReplyFate<'a> {
    /// The fate of the replies of a `kind` comment on Cloud whose parent
    /// comment, if it is a reply, is `parent`.
    fn on_cloud(kind: CommentKind, parent: Option<&'a str>) -> Self {
        match (kind, parent) {
            (CommentKind::Footer, None) => Self::TopLevel,
            (CommentKind::Footer, Some(parent)) => Self::MovedUp(parent),
            (CommentKind::Inline, None) => Self::Unanchored,
            (CommentKind::Inline, Some(_)) => Self::Unknown,
        }
    }
}

/// The replies of a comment, and what deleting it does to them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OrphanedReplies {
    /// `2 direct replies (124, 125)`.
    listed: String,
    /// A sentence without its full stop.
    consequence: String,
}

impl OrphanedReplies {
    /// The replies `ids` of a `kind` comment, which meet `fate`.
    fn new(ids: &[String], kind: CommentKind, fate: ReplyFate<'_>) -> Self {
        let count = ids.len();
        // Footer replies nest, so only the first level is counted.
        let direct = match kind {
            CommentKind::Footer => "direct ",
            CommentKind::Inline => "",
        };
        let one = count == 1;
        let (noun, the, them, their) = if one {
            ("reply", "the reply", "it", "its")
        } else {
            ("replies", "the replies", "them", "their")
        };
        let mut named = ids[..count.min(NAMED_REPLIES)].join(", ");
        if count > NAMED_REPLIES {
            named.push_str(&format!(" and {} more", count - NAMED_REPLIES));
        }
        let kept = format!("Confluence does not delete {the} with it, but");
        let timed = format!("the time of the delete as {their} creation time");
        let consequence = match fate {
            ReplyFate::TopLevel => {
                let become_top_level = if one {
                    "makes it a top-level comment"
                } else {
                    "makes them top-level comments"
                };
                format!("{kept} {become_top_level}, keeping {their} own replies, with {timed}")
            }
            ReplyFate::MovedUp(parent) => {
                let reply = if one { "a reply" } else { "replies" };
                format!(
                    "{kept} makes {them} {reply} to comment {parent}, keeping {their} own \
                     replies, with {timed}"
                )
            }
            ReplyFate::Unanchored => {
                let become_separate = if one {
                    "makes it a separate open inline comment"
                } else {
                    "makes them separate open inline comments"
                };
                format!("{kept} {become_separate}, anchored to no text, with {timed}")
            }
            ReplyFate::Unknown => format!(
                "Confluence may delete {the} with the comment, or leave {them} outside the \
                 thread; neither can be undone"
            ),
        };
        Self {
            listed: format!("{count} {direct}{noun} ({named})"),
            consequence,
        }
    }
}

/// Whether two readings of a comment's body say the same. ADF is compared as
/// [`same_document`] compares it, which sets aside what Confluence fills in
/// itself; anything else as text.
fn same_comment_body(a: Option<&str>, b: Option<&str>) -> bool {
    let parsed = |body: Option<&str>| body.and_then(|b| serde_json::from_str::<Value>(b).ok());
    match (parsed(a), parsed(b)) {
        (Some(a), Some(b)) => same_document(Some(&a), Some(&b)),
        _ => a == b,
    }
}

impl CommentDeleteTarget {
    /// Checks this reading of a comment, which a question about deleting it
    /// was asked about, against `now`, the comment as read again after the
    /// answer. Only the body counts: resolving or reopening an inline comment
    /// moves its version too.
    ///
    /// # Errors
    ///
    /// When the body differs, as the delete cannot be undone.
    pub fn ensure_unchanged(&self, now: &Self) -> Result<()> {
        if !same_comment_body(self.body.as_deref(), now.body.as_deref()) {
            anyhow::bail!(
                "{} was not deleted: its body changed while you were asked, and a deleted comment \
                 cannot be restored. Nothing was deleted: look at the comment, then run the \
                 command again",
                capitalised(&self.name)
            );
        }
        Ok(())
    }

    /// Refuses this comment, naming its replies, when it has any and
    /// `on_replies` does not allow deleting it with them.
    pub(super) fn refuse_replies(&self, on_replies: OnReplies) -> Result<()> {
        if let (Some(replies), OnReplies::Refuse(how)) = (&self.replies, on_replies) {
            let how = how
                .map(|how| format!(". To delete it anyway, {how}"))
                .unwrap_or_default();
            anyhow::bail!(
                "Not deleting {}: it has {}. {}{how}",
                self.name,
                replies.listed,
                replies.consequence
            );
        }
        Ok(())
    }

    /// Whether `other` has the same replies, with the same fate, as this
    /// reading: whether a question that named these named those.
    #[must_use]
    pub fn has_replies_of(&self, other: &Self) -> bool {
        self.replies == other.replies
    }

    /// What the delete will do to the comment's replies, for the question and
    /// the dry run, or `None` when it has none.
    pub fn replies_notice(&self) -> Option<String> {
        self.replies
            .as_ref()
            .map(|replies| format!("It has {}. {}.", replies.listed, replies.consequence))
    }

    /// The same as a warning to give once the comment is deleted.
    pub fn replies_warning(&self) -> Option<String> {
        self.replies.as_ref().map(|replies| {
            format!(
                "{} had {} when it was deleted. {}",
                capitalised(&self.name),
                replies.listed,
                replies.consequence
            )
        })
    }

    /// What the delete leaves in the body, to say once the comment is deleted,
    /// or `None` when the read named no highlight mark of its own.
    ///
    /// Cloud takes no mark out of the body, and makes no new version of it
    /// (rust-works/jiraiya#683). The body is not read, and may have lost the
    /// mark before the delete, so the note does not say it is there.
    pub fn mark_note(&self) -> Option<String> {
        self.mark.as_ref().map(|Mark { id, on }| {
            format!(
                "Confluence leaves the body{on} as it was, so any highlight mark there with \
                 annotation-id {id} stays, though page view does not show it. To remove it, \
                 write the content without that annotation-id, keeping the text."
            )
        })
    }
}

/// The highlight mark of the `kind` comment `read` from Cloud. Only an inline
/// comment that starts a thread has one, and one anchored to no text has a
/// marker that is empty or left out.
fn own_mark(kind: CommentKind, read: &Value) -> Option<Mark> {
    if kind != CommentKind::Inline || !read["parentCommentId"].is_null() {
        return None;
    }
    read["properties"]["inlineMarkerRef"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(|id| Mark {
            id: terminal::line(id),
            on: holder(read),
        })
}

/// Splits the label `names` a removal was given into those among the labels
/// `on` the content and those that are not, each in the order given.
///
/// Confluence stores a label lower-cased, beyond ASCII too, so case is
/// ignored.
pub fn partition_labels(names: Vec<String>, on: &[String]) -> (Vec<String>, Vec<String>) {
    names.into_iter().partition(|name| {
        let name = name.to_lowercase();
        on.iter().any(|label| label.to_lowercase() == name)
    })
}

/// The content a restriction is about to be revoked from, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestrictionRemovalTarget {
    /// `folder 456`.
    pub name: String,
    /// Whether the user or group holds the restriction on it.
    pub in_place: bool,
}

/// A reply, as far as counting the replies of a comment reads it.
#[derive(Deserialize)]
struct ReplyEntry {
    id: String,
}

/// An attachment as read before its delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDeleteTarget {
    /// `attachment att123 (report.pdf on page 456)`.
    pub name: String,
    /// Its status, such as `current`, or `trashed` once it is in the trash,
    /// when Confluence says.
    pub status: Option<String>,
    /// Its file name, as the site has it.
    pub title: String,
    /// Its version number, when Confluence says. A new upload, which may
    /// rename it, adds one.
    pub version: Option<u32>,
    /// The content holding it, such as `page 456`, when Confluence says.
    pub holder: Option<String>,
}

impl ConfluenceApi {
    /// Names comment `comment_id`, which the caller says is a `kind` comment,
    /// and checks that it can be deleted: the check
    /// [`Self::delete_page_comment`] makes before it sends anything, which a
    /// question or a dry run makes alone.
    ///
    /// Cloud's v2 API serves each kind at its own endpoint and answers 404
    /// for the other kind's IDs, so a 404 is followed by a read as the other
    /// kind, and a comment of the other kind is refused as such rather than
    /// as missing. On Server and Data Center the comment's type and location
    /// are checked instead.
    ///
    /// A comment with replies is refused, naming them, unless `on_replies`
    /// is [`OnReplies::Orphan`] (rust-works/jiraiya#496).
    pub async fn comment_delete_target(
        &self,
        comment_id: &str,
        kind: CommentKind,
        on_replies: OnReplies,
    ) -> Result<CommentDeleteTarget> {
        let target = self.read_comment_delete_target(comment_id, kind).await?;
        target.refuse_replies(on_replies)?;
        Ok(target)
    }

    /// [`Self::comment_delete_target`] before its replies are held against
    /// the delete: every failure here is of a read, or of what a read found.
    pub(super) async fn read_comment_delete_target(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<CommentDeleteTarget> {
        let mut name = format!("{kind} comment {comment_id}");
        // The comment as Cloud gives it, which says whether it is a reply.
        let mut read = None;
        let body;
        if self.client.is_confluence_server_dc() {
            body = self.v1_check_comment(comment_id, kind).await?;
        } else {
            let comment = match self.read_comment_with_body(comment_id, kind).await {
                Err(err) if is_not_found(&err) => {
                    return Err(self
                        .comment_not_of_kind(err, comment_id, kind, "deleted")
                        .await)
                }
                read => read?,
            };
            name.push_str(&holder(&comment));
            body = comment["body"]["atlas_doc_format"]["value"]
                .as_str()
                .map(str::to_string);
            read = Some(comment);
        }
        let ids = self
            .direct_reply_ids(comment_id, kind)
            .await
            .with_context(|| {
                format!("Could not check {name} for replies, so nothing was deleted")
            })?;
        let fate = read.as_ref().map_or(ReplyFate::Unknown, |comment| {
            ReplyFate::on_cloud(kind, comment["parentCommentId"].as_str())
        });
        let replies = (!ids.is_empty()).then(|| OrphanedReplies::new(&ids, kind, fate));
        let mark = read.as_ref().and_then(|comment| own_mark(kind, comment));
        Ok(CommentDeleteTarget {
            name,
            replies,
            mark,
            body,
        })
    }

    /// The IDs of the direct replies of comment `comment_id`: the `children`
    /// of a `kind` comment, or its `child/comment` listing on Server and Data
    /// Center.
    async fn direct_reply_ids(&self, comment_id: &str, kind: CommentKind) -> Result<Vec<String>> {
        let url = if self.client.is_confluence_server_dc() {
            self.client.confluence_rest_url(&format!(
                "content/{}/child/comment?limit=250",
                path_segment("comment ID", comment_id)?
            ))
        } else {
            format!("{}/children?limit=250", self.comment_url(comment_id, kind)?)
        };
        let replies: Vec<ReplyEntry> = self
            .drain_listing(url, "Confluence comment replies")
            .await?;
        Ok(replies.into_iter().map(|reply| reply.id).collect())
    }

    /// Names attachment `attachment_id`:
    /// `attachment att123 (report.pdf on page 456)`, and gives its status,
    /// since one in the trash can only be purged (rust-works/jiraiya#494), and
    /// what a purge is held to after its question
    /// (rust-works/jiraiya#714).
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
        let holder = entry.owner().map(|(collection, id)| match collection {
            "pages" => format!("page {id}"),
            "blogposts" => format!("blog post {id}"),
            _ => format!("custom content {id}"),
        });
        let on = holder
            .as_deref()
            .map(|holder| format!(" on {holder}"))
            .unwrap_or_default();
        Ok(AttachmentDeleteTarget {
            name: format!("{target} ({}{on})", terminal::line(&entry.title)),
            status: entry.status,
            version: entry.version.map(|v| v.number),
            title: entry.title,
            holder,
        })
    }

    /// Whether `account_id` (you when `None`) watches `target`, read before
    /// the watch is removed, so that a missing page or space fails there.
    ///
    /// The caller checks the target with `ConfluenceApi::watch_url` first.
    pub async fn watch_removal_target(
        &self,
        target: WatchTarget<'_>,
        account_id: Option<&str>,
    ) -> Result<bool> {
        let who = account_id.unwrap_or("you");
        let verb = if account_id.is_some() { "is" } else { "are" };
        let status = self
            .watch_status(target, account_id)
            .await
            .with_context(|| {
                format!(
                    "Could not read whether {who} {verb} watching {target}, so nothing was \
                     removed"
                )
            })?;
        Ok(status.watching)
    }

    /// The labels on content `id`, which `confluence label remove` was given
    /// as `content_type` content, with what it is, read before the removal is
    /// confirmed. See [`ConfluenceApi::find_labels`].
    pub async fn label_removal_target(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<(ConfluenceContentType, Vec<String>)> {
        let (found, labels) = self
            .find_labels(content_type, id, hint, Some("removed"))
            .await?;
        Ok((found, labels.into_iter().map(|label| label.name).collect()))
    }

    /// Names content `content_id` and reads whether `restriction` is in place
    /// on it, before the restriction is revoked. Fails when the content is not
    /// there or is in the trash, when its restrictions cannot be read, or when
    /// revoking `read` from a user or group that also holds `update` on
    /// content that would remain view-restricted (rust-works/jiraiya#814).
    ///
    /// Reads the content's restrictions once, which every type that has them
    /// serves (rust-works/jiraiya#796). On Confluence Cloud, a user or group
    /// holding `update` on view-restricted content implicitly holds `read`, so
    /// revoking `read` while `update` is still held either silently succeeds
    /// (HTTP 200) without removing `read` or fails with HTTP 400; `update`
    /// must be revoked first unless this subject is the sole holder of `read`
    /// (which lifts the view restriction).
    pub async fn restriction_removal_target(
        &self,
        content_id: &str,
        restriction: &ResolvedRestriction,
    ) -> Result<RestrictionRemovalTarget> {
        let on = match self
            .get_content_restrictions(content_id, RestrictionReadOptions::default())
            .await
        {
            Ok(on) => on,
            Err(err) => {
                return Err(self
                    .explain_unread_restrictions(err, content_id, "revoked")
                    .await)
            }
        };
        let name = format!(
            "{} {content_id}",
            terminal::line(content_noun(on.content_type.as_deref()))
        );
        let in_place = on.names(restriction.operation(), &restriction.subject);
        if in_place
            && restriction.operation() == "read"
            && on.names("update", &restriction.subject)
            && on.subject_count("read") > 1
        {
            let who = terminal::line(&restriction.subject.label());
            anyhow::bail!(
                "Cannot revoke the read restriction on {name} from {who}: on view-restricted \
                 content a user or group holding update also holds read, so nothing was revoked. \
                 Revoke update first."
            );
        }
        Ok(RestrictionRemovalTarget { name, in_place })
    }

    /// Why the restrictions of content `content_id` could not be read before a
    /// grant or a revocation, given the failure `err` of that read. `done`
    /// says what was not: `granted` or `revoked`.
    ///
    /// Confluence keeps the restrictions of trashed content but answers 404
    /// for them, so a 404 is followed by a read of the content, to tell the
    /// trash from content that is missing. Content is called missing only when
    /// each of those reads answers 404 too.
    pub(super) async fn explain_unread_restrictions(
        &self,
        err: anyhow::Error,
        content_id: &str,
        done: &str,
    ) -> anyhow::Error {
        let content = format!("content {content_id}");
        if !is_not_found(&err) {
            return err.context(unread_restriction(&content, done));
        }
        match self.find_trashable(content_id).await {
            Err(failed) => failed.context(unread_restriction(&content, done)),
            Ok(None) => missing_target_of(err, &content, done),
            Ok(Some((content_type, state))) => {
                let name = format!("{} {content_id}", content_noun(Some(content_type)));
                if state.status == "trashed" {
                    err.context(format!(
                        "{} is in the trash, and Confluence does not give the restrictions of \
                         trashed content, so nothing was {done}: restore it first",
                        capitalised(&name)
                    ))
                } else {
                    err.context(unread_restriction(&name, done))
                }
            }
        }
    }

    /// The type and state of content `content_id` among the types read to
    /// find it in the trash ([`TRASHABLE_READS`]), or `None` when each read
    /// answers 404, as for an ID that is not a number, which they do not take.
    ///
    /// # Errors
    ///
    /// The first read that failed, when no other found the content.
    async fn find_trashable(
        &self,
        content_id: &str,
    ) -> Result<Option<(&'static str, ConfluenceV2ContentState)>> {
        if !content_id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(None);
        }
        let mut failed = None;
        for &(content_type, collection) in TRASHABLE_READS {
            match self.read_content_state(collection, content_id).await {
                Ok(Some(state)) => return Ok(Some((content_type, state))),
                Ok(None) => {}
                Err(err) => {
                    failed.get_or_insert(err);
                }
            }
        }
        failed.map_or(Ok(None), Err)
    }

    /// The state of content `content_id` as the v2 `collection` reads it, or
    /// `None` when that answers 404.
    async fn read_content_state(
        &self,
        collection: &str,
        content_id: &str,
    ) -> Result<Option<ConfluenceV2ContentState>> {
        let url = self.container_url(collection, content_id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence content")?;
        match AtlassianClient::ensure_success(response).await {
            Err(err) if is_not_found(&err) => Ok(None),
            response => AtlassianClient::parse_json(
                response?,
                "Failed to parse Confluence content response",
            )
            .await
            .map(Some),
        }
    }
}

/// What a failed read before a grant or a revocation says of the content
/// `name`: that nothing was `done`.
fn unread_restriction(name: &str, done: &str) -> String {
    format!("Could not read the restriction on {name}, so nothing was {done}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_api::LABELS_CLI;
    use serde_json::Value;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A delete's default: a comment with replies is refused.
    const REFUSE: OnReplies = OnReplies::Refuse(Some("pass --orphan-replies"));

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

    /// Answers a read of the replies at `route` with the comments `ids`.
    async fn serve_replies(server: &MockServer, route: &str, ids: &[&str]) {
        let results: Vec<Value> = ids.iter().map(|id| serde_json::json!({"id": id})).collect();
        serve(server, route, serde_json::json!({"results": results})).await;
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
        for route in [
            "/wiki/api/v2/footer-comments/5/children",
            "/wiki/api/v2/inline-comments/6/children",
            "/wiki/api/v2/footer-comments/7/children",
        ] {
            serve_replies(&server, route, &[]).await;
        }
        let api = api(&server.uri());
        for (id, kind, name) in [
            ("5", CommentKind::Footer, "footer comment 5 on page 456"),
            (
                "6",
                CommentKind::Inline,
                "inline comment 6 on blog post 789",
            ),
            ("7", CommentKind::Footer, "footer comment 7"),
        ] {
            let target = api.comment_delete_target(id, kind, REFUSE).await.unwrap();
            assert_eq!(target.name, name);
            assert_eq!(target.replies_notice(), None);
            assert_eq!(target.replies_warning(), None);
        }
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
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 5 is an inline comment, not a footer comment, so nothing was deleted; give \
             its kind as inline"
        );
        let err = api
            .comment_delete_target("6", CommentKind::Inline, REFUSE)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 6 is a footer comment, not an inline comment, so nothing was deleted; give \
             its kind as footer"
        );
        let err = api
            .comment_delete_target("9", CommentKind::Footer, REFUSE)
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
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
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
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err();
        assert!(err.to_string().ends_with("so nothing was deleted"), "{err}");
        assert!(format!("{err:#}").contains("400"), "{err:#}");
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
        serve_replies(&server, "/rest/api/content/5/child/comment", &[]).await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        assert_eq!(
            api.comment_delete_target("5", CommentKind::Inline, REFUSE)
                .await
                .unwrap()
                .name,
            "inline comment 5"
        );
        let err = api
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not a footer comment"), "{err}");
    }

    /// What Server and Data Center do with the replies is not known, so the
    /// refusal does not say they move to the top level.
    #[tokio::test]
    async fn a_comment_with_replies_on_server_dc_is_refused() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/api/content/5",
            serde_json::json!({
                "id": "5", "type": "comment", "extensions": {"location": "footer"}
            }),
        )
        .await;
        serve_replies(&server, "/rest/api/content/5/child/comment", &["8"]).await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let err = api
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Not deleting footer comment 5: it has 1 direct reply (8). Confluence may delete the \
             reply with the comment, or leave it outside the thread; neither can be undone. To \
             delete it anyway, pass --orphan-replies"
        );
    }

    /// rust-works/jiraiya#683: only an inline comment that starts a thread and
    /// has a marker leaves a mark of its own behind.
    #[tokio::test]
    async fn only_a_comment_with_a_mark_of_its_own_leaves_one_behind() {
        let marked = serde_json::json!({"inlineMarkerRef": "m-1"});
        for (kind, mut read, on) in [
            (
                CommentKind::Inline,
                serde_json::json!({"properties": marked}),
                Some(""),
            ),
            (
                CommentKind::Inline,
                serde_json::json!({"pageId": "456", "properties": marked}),
                Some(" on page 456"),
            ),
            (
                CommentKind::Inline,
                serde_json::json!({"blogPostId": "789", "properties": marked}),
                Some(" on blog post 789"),
            ),
            (
                CommentKind::Inline,
                serde_json::json!({"parentCommentId": "4", "properties": marked}),
                None,
            ),
            (
                CommentKind::Footer,
                serde_json::json!({"properties": marked}),
                None,
            ),
            (
                CommentKind::Inline,
                serde_json::json!({"properties": {"inlineMarkerRef": ""}}),
                None,
            ),
            (CommentKind::Inline, serde_json::json!({}), None),
        ] {
            let server = MockServer::start().await;
            let route = format!("/wiki/api/v2/{kind}-comments/5");
            read["id"] = serde_json::json!("5");
            serve(&server, &route, read.clone()).await;
            serve_replies(&server, &format!("{route}/children"), &[]).await;
            let note = api(&server.uri())
                .comment_delete_target("5", kind, REFUSE)
                .await
                .unwrap()
                .mark_note();
            let expected = on.map(|on| {
                format!(
                    "Confluence leaves the body{on} as it was, so any highlight mark there \
                     with annotation-id m-1 stays, though page view does not show it. To \
                     remove it, write the content without that annotation-id, keeping the text."
                )
            });
            assert_eq!(note, expected, "{kind} {read}");
        }
    }

    /// Answers the read of footer comment 5 on page 456, whose replies are
    /// `ids`.
    async fn footer_thread(server: &MockServer, ids: &[&str]) {
        serve(
            server,
            "/wiki/api/v2/footer-comments/5",
            serde_json::json!({"id": "5", "pageId": "456"}),
        )
        .await;
        serve_replies(server, "/wiki/api/v2/footer-comments/5/children", ids).await;
    }

    /// rust-works/jiraiya#496: deleting a footer comment promotes its replies,
    /// so it is refused unless asked for.
    #[tokio::test]
    async fn a_footer_comment_with_replies_is_refused_naming_them() {
        let server = MockServer::start().await;
        footer_thread(&server, &["8", "9"]).await;
        let api = api(&server.uri());
        let err = api
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Not deleting footer comment 5 on page 456: it has 2 direct replies (8, 9). \
             Confluence does not delete the replies with it, but makes them top-level comments, \
             keeping their own replies, with the time of the delete as their creation time. To \
             delete it anyway, pass --orphan-replies"
        );
        // With no way to allow it, the refusal ends at what would happen.
        let err = api
            .comment_delete_target("5", CommentKind::Footer, OnReplies::Refuse(None))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .ends_with("with the time of the delete as their creation time"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn allowed_replies_are_described_before_and_after_the_delete() {
        let server = MockServer::start().await;
        footer_thread(&server, &["8"]).await;
        let target = api(&server.uri())
            .comment_delete_target("5", CommentKind::Footer, OnReplies::Orphan)
            .await
            .unwrap();
        assert_eq!(
            target.replies_notice().unwrap(),
            "It has 1 direct reply (8). Confluence does not delete the reply with it, but makes \
             it a top-level comment, keeping its own replies, with the time of the delete as its \
             creation time."
        );
        assert_eq!(
            target.replies_warning().unwrap(),
            "Footer comment 5 on page 456 had 1 direct reply (8) when it was deleted. Confluence \
             does not delete the reply with it, but makes it a top-level comment, keeping its own \
             replies, with the time of the delete as its creation time"
        );
    }

    /// rust-works/jiraiya#574: what Cloud does with the replies depends on
    /// the comment deleted. An inline reply has none there, so nothing is
    /// said to be known of one that does.
    #[tokio::test]
    async fn each_comment_says_what_becomes_of_its_replies() {
        let server = MockServer::start().await;
        for (segment, id, parent) in [
            ("inline-comments", "6", None),
            ("footer-comments", "7", Some("5")),
            ("inline-comments", "4", Some("6")),
        ] {
            let mut body = serde_json::json!({"id": id});
            if let Some(parent) = parent {
                body["parentCommentId"] = Value::from(parent);
            }
            serve(&server, &format!("/wiki/api/v2/{segment}/{id}"), body).await;
            let children = format!("/wiki/api/v2/{segment}/{id}/children");
            serve_replies(&server, &children, &["8", "9"]).await;
        }
        let api = api(&server.uri());
        for (id, kind, expected) in [
            (
                "6",
                CommentKind::Inline,
                "it has 2 replies (8, 9). Confluence does not delete the replies with it, but \
                 makes them separate open inline comments, anchored to no text, with the time of \
                 the delete as their creation time",
            ),
            (
                "7",
                CommentKind::Footer,
                "it has 2 direct replies (8, 9). Confluence does not delete the replies with it, \
                 but makes them replies to comment 5, keeping their own replies, with the time of \
                 the delete as their creation time",
            ),
            (
                "4",
                CommentKind::Inline,
                "it has 2 replies (8, 9). Confluence may delete the replies with the comment, or \
                 leave them outside the thread; neither can be undone",
            ),
        ] {
            let err = api
                .comment_delete_target(id, kind, REFUSE)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{err}");
        }
    }

    /// The one reply of a footer reply or of an inline thread.
    #[test]
    fn one_moved_reply_is_spoken_of_alone() {
        let ids = ["8".to_string()];
        for (kind, fate, consequence) in [
            (
                CommentKind::Footer,
                ReplyFate::MovedUp("5"),
                "Confluence does not delete the reply with it, but makes it a reply to comment 5, \
                 keeping its own replies, with the time of the delete as its creation time",
            ),
            (
                CommentKind::Inline,
                ReplyFate::Unanchored,
                "Confluence does not delete the reply with it, but makes it a separate open \
                 inline comment, anchored to no text, with the time of the delete as its creation \
                 time",
            ),
        ] {
            assert_eq!(
                OrphanedReplies::new(&ids, kind, fate).consequence,
                consequence
            );
        }
    }

    #[tokio::test]
    async fn a_long_list_of_replies_is_counted_past_the_first_ten() {
        let server = MockServer::start().await;
        let ids: Vec<String> = (10..22).map(|id| id.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        footer_thread(&server, &ids).await;
        let err = api(&server.uri())
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("12 direct replies (10, 11, 12, 13, 14, 15, 16, 17, 18, 19 and 2 more)"),
            "{err}"
        );
    }

    /// The replies past the first response count too.
    #[tokio::test]
    async fn every_page_of_replies_is_counted() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/5",
            serde_json::json!({"id": "5"}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/footer-comments/5/children"))
            .and(wiremock::matchers::query_param("cursor", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "9"}]})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/5/children",
            serde_json::json!({
                "results": [],
                "_links": {"next": "/wiki/api/v2/footer-comments/5/children?cursor=2"}
            }),
        )
        .await;
        let err = api(&server.uri())
            .comment_delete_target("5", CommentKind::Footer, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("1 direct reply (9)"), "{err}");
    }

    #[tokio::test]
    async fn a_comment_whose_replies_cannot_be_read_is_not_deleted() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/footer-comments/5",
            serde_json::json!({"id": "5", "pageId": "456"}),
        )
        .await;
        let api = api(&server.uri());
        for on_replies in [REFUSE, OnReplies::Orphan] {
            let err = api
                .delete_page_comment("5", CommentKind::Footer, on_replies)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Could not check footer comment 5 on page 456 for replies, so nothing was \
                 deleted"
            );
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#496: the delete itself checks, whatever came before
    /// it, since Cloud deletes a comment from either kind's endpoint.
    #[tokio::test]
    async fn a_refused_delete_sends_nothing() {
        let server = MockServer::start().await;
        footer_thread(&server, &["8"]).await;
        let api = api(&server.uri());
        for (id, kind, expected) in [
            ("5", CommentKind::Footer, "Not deleting footer comment 5"),
            ("5", CommentKind::Inline, "Comment 5 is a footer comment"),
            ("9", CommentKind::Inline, "Inline comment 9 does not exist"),
        ] {
            let err = api
                .delete_page_comment(id, kind, REFUSE)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(expected), "{err}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_allowed_delete_returns_the_replies_it_left() {
        let server = MockServer::start().await;
        footer_thread(&server, &["8"]).await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/footer-comments/5"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let deleted = api(&server.uri())
            .delete_page_comment("5", CommentKind::Footer, OnReplies::Orphan)
            .await
            .unwrap();
        assert!(deleted.replies_warning().is_some());
        assert_eq!(
            crate::test_support::writes_sent(&server).await,
            ["DELETE /wiki/api/v2/footer-comments/5"]
        );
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
            api.label_removal_target(ConfluenceContentType::Page, "456", LABELS_CLI)
                .await
                .unwrap(),
            (ConfluenceContentType::Page, vec!["a".to_string()])
        );
        let err = api
            .label_removal_target(ConfluenceContentType::BlogPost, "9", LABELS_CLI)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Blog post 9 does not exist, or you cannot see it, so nothing was removed"
        );
        // Neither a page nor a blog post: named as the page asked for.
        let err = api
            .label_removal_target(ConfluenceContentType::Page, "9", LABELS_CLI)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Page 9 does not exist, or you cannot see it, so nothing was removed"
        );
    }

    const RESTRICTED_USER: &str = "0123456789abcdef01234567";

    /// Mounts the read of the restrictions of content `id`, naming it as
    /// `content_type` content with the given view and edit users and groups.
    async fn serve_restrictions(
        server: &MockServer,
        id: &str,
        content_type: Option<&str>,
        read_users: &[&str],
        read_groups: &[(&str, &str)],
        update_users: &[&str],
        update_groups: &[(&str, &str)],
    ) {
        let entry = |operation: &str, users: &[&str], groups: &[(&str, &str)]| {
            let users: Vec<_> = users
                .iter()
                .map(|account_id| serde_json::json!({"accountId": account_id}))
                .collect();
            let groups: Vec<_> = groups
                .iter()
                .map(|(gid, name)| serde_json::json!({"id": gid, "name": name}))
                .collect();
            let mut obj = serde_json::json!({
                "operation": operation,
                "restrictions": {
                    "user": {"results": users},
                    "group": {"results": groups}
                }
            });
            if let Some(ct) = content_type {
                obj["content"] = serde_json::json!({"type": ct, "title": "T"});
            }
            obj
        };
        Mock::given(method("GET"))
            .and(path(format!("/wiki/rest/api/content/{id}/restriction")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    entry("read", read_users, read_groups),
                    entry("update", update_users, update_groups)
                ]
            })))
            .mount(server)
            .await;
    }

    /// What [`ConfluenceApi::restriction_removal_target`] says of a user's
    /// read restriction on content `id`.
    async fn removal_target(api: &ConfluenceApi, id: &str) -> Result<RestrictionRemovalTarget> {
        let restriction = api
            .resolve_restriction(id, "read", Some(RESTRICTED_USER), None)
            .await
            .unwrap();
        api.restriction_removal_target(id, &restriction).await
    }

    async fn requested(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect()
    }

    /// rust-works/jiraiya#796: any content that serves restrictions, whatever
    /// its type, is named by that type, with the restriction in place or not.
    #[tokio::test]
    async fn a_restriction_is_in_place_or_not_on_content_of_any_type() {
        for (content_type, noun) in [
            ("page", "page"),
            ("blogpost", "blog post"),
            ("folder", "folder"),
            ("comment", "comment"),
            ("whiteboard", "whiteboard"),
        ] {
            let server = MockServer::start().await;
            serve_restrictions(
                &server,
                "456",
                Some(content_type),
                &[RESTRICTED_USER],
                &[],
                &[],
                &[],
            )
            .await;
            serve_restrictions(&server, "457", Some(content_type), &[], &[], &[], &[]).await;
            let api = api(&server.uri());

            assert_eq!(
                removal_target(&api, "456").await.unwrap(),
                RestrictionRemovalTarget {
                    name: format!("{noun} 456"),
                    in_place: true
                }
            );
            assert_eq!(
                removal_target(&api, "457").await.unwrap(),
                RestrictionRemovalTarget {
                    name: format!("{noun} 457"),
                    in_place: false
                }
            );
            assert_eq!(
                requested(&server).await,
                [
                    "/wiki/rest/api/content/456/restriction",
                    "/wiki/rest/api/content/457/restriction",
                ]
            );
        }
    }

    #[tokio::test]
    async fn content_of_an_unsaid_type_is_called_content() {
        let server = MockServer::start().await;
        serve_restrictions(&server, "456", None, &[], &[], &[], &[]).await;
        let target = removal_target(&api(&server.uri()), "456").await.unwrap();
        assert_eq!(target.name, "content 456");
        assert!(!target.in_place);
    }

    /// rust-works/jiraiya#814: revoking `read` from a user or group that also
    /// holds `update` while another subject holds `read` is refused.
    #[tokio::test]
    async fn revoking_read_while_holding_update_on_view_restricted_content_is_refused() {
        const OTHER_USER: &str = "0000000000000000000acc02";
        const GROUP_ID: &str = "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a";

        // User holding read + update while another user also holds read.
        let server = MockServer::start().await;
        serve_restrictions(
            &server,
            "456",
            Some("page"),
            &[RESTRICTED_USER, OTHER_USER],
            &[],
            &[RESTRICTED_USER],
            &[],
        )
        .await;
        let err = removal_target(&api(&server.uri()), "456")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Cannot revoke the read restriction on page 456 from user {RESTRICTED_USER}: on \
                 view-restricted content a user or group holding update also holds read, so \
                 nothing was revoked. Revoke update first."
            )
        );

        // Group holding read + update while a user also holds read.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/group/by-id"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": GROUP_ID, "name": "devs"})),
            )
            .mount(&server)
            .await;
        serve_restrictions(
            &server,
            "456",
            Some("page"),
            &[RESTRICTED_USER],
            &[(GROUP_ID, "devs")],
            &[RESTRICTED_USER],
            &[(GROUP_ID, "devs")],
        )
        .await;
        let api = api(&server.uri());
        let restriction = api
            .resolve_restriction("456", "read", None, Some(GROUP_ID))
            .await
            .unwrap();
        let err = api
            .restriction_removal_target("456", &restriction)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Cannot revoke the read restriction on page 456 from group devs ({GROUP_ID}): on \
                 view-restricted content a user or group holding update also holds read, so \
                 nothing was revoked. Revoke update first."
            )
        );
    }

    /// rust-works/jiraiya#814: revoking `read` when the subject is the sole
    /// holder of `read` (lifting the view restriction), or does not hold
    /// `update`, or revoking `update` itself, is allowed.
    #[tokio::test]
    async fn revoking_sole_read_or_read_without_update_or_update_is_allowed() {
        const OTHER_USER: &str = "0000000000000000000acc02";

        // Sole read holder who also holds update -> lifts view restriction.
        let server = MockServer::start().await;
        serve_restrictions(
            &server,
            "456",
            Some("page"),
            &[RESTRICTED_USER],
            &[],
            &[RESTRICTED_USER],
            &[],
        )
        .await;
        assert_eq!(
            removal_target(&api(&server.uri()), "456").await.unwrap(),
            RestrictionRemovalTarget {
                name: "page 456".to_string(),
                in_place: true,
            }
        );

        // Read holder who does not hold update, with another read holder.
        let server = MockServer::start().await;
        serve_restrictions(
            &server,
            "456",
            Some("page"),
            &[RESTRICTED_USER, OTHER_USER],
            &[],
            &[OTHER_USER],
            &[],
        )
        .await;
        assert_eq!(
            removal_target(&api(&server.uri()), "456").await.unwrap(),
            RestrictionRemovalTarget {
                name: "page 456".to_string(),
                in_place: true,
            }
        );

        // Revoking `update` while also holding `read` with another read holder.
        let server = MockServer::start().await;
        serve_restrictions(
            &server,
            "456",
            Some("page"),
            &[RESTRICTED_USER, OTHER_USER],
            &[],
            &[RESTRICTED_USER],
            &[],
        )
        .await;
        let api = api(&server.uri());
        let restriction = api
            .resolve_restriction("456", "update", Some(RESTRICTED_USER), None)
            .await
            .unwrap();
        assert_eq!(
            api.restriction_removal_target("456", &restriction)
                .await
                .unwrap(),
            RestrictionRemovalTarget {
                name: "page 456".to_string(),
                in_place: true,
            }
        );
    }

    /// Content that is nothing: the restriction is not asked about.
    #[tokio::test]
    async fn a_restriction_of_missing_content_is_not_asked_about() {
        let server = MockServer::start().await;
        let err = removal_target(&api(&server.uri()), "458")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Content 458 does not exist, or you cannot see it, so nothing was revoked"
        );
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert_eq!(
            requested(&server).await,
            [
                "/wiki/rest/api/content/458/restriction",
                "/wiki/api/v2/pages/458",
                "/wiki/api/v2/blogposts/458",
                "/wiki/api/v2/folders/458",
            ]
        );
    }

    /// An ID the v2 reads do not take is not asked of them.
    #[tokio::test]
    async fn a_missing_attachment_id_is_not_read_through_v2() {
        let server = MockServer::start().await;
        let err = removal_target(&api(&server.uri()), "att458")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Content att458 does not exist, or you cannot see it, so nothing was revoked"
        );
        assert_eq!(requested(&server).await.len(), 1);
    }

    /// Confluence answers 404 for the restrictions of trashed content, which
    /// it keeps, so that is not taken for content without the restriction, nor
    /// for content that is not there.
    #[tokio::test]
    async fn trashed_content_is_not_said_to_be_without_the_restriction() {
        for (collection, name) in [
            ("pages", "Page 456"),
            ("blogposts", "Blog post 456"),
            ("folders", "Folder 456"),
        ] {
            let server = MockServer::start().await;
            serve(
                &server,
                &format!("/wiki/api/v2/{collection}/456"),
                serde_json::json!({"id": "456", "status": "trashed", "title": "T", "spaceId": "1"}),
            )
            .await;
            let err = removal_target(&api(&server.uri()), "456")
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "{name} is in the trash, and Confluence does not give the restrictions of \
                     trashed content, so nothing was revoked: restore it first"
                )
            );
            assert!(format!("{err:#}").contains("404"), "{err:#}");
        }
    }

    /// Content that is there and not trashed, whose restrictions answer 404
    /// all the same, is not called missing.
    #[tokio::test]
    async fn restrictions_not_found_on_content_that_is_there_are_unread() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/wiki/api/v2/folders/456",
            serde_json::json!({"id": "456", "status": "current", "title": "T", "spaceId": "1"}),
        )
        .await;
        let err = removal_target(&api(&server.uri()), "456")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not read the restriction on folder 456, so nothing was revoked"
        );
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    /// A page, blog post or folder read that fails after the restrictions'
    /// 404 does not call the content missing: it may be in the trash.
    #[tokio::test]
    async fn content_is_not_called_missing_when_a_trash_read_fails() {
        for response in [
            ResponseTemplate::new(403),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/456"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = removal_target(&api(&server.uri()), "456")
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Could not read the restriction on content 456, so nothing was revoked"
            );
            let chain = format!("{err:#}");
            assert!(chain.contains("403") || chain.contains("parse"), "{chain}");
            // The other types are still asked.
            assert_eq!(requested(&server).await.len(), 4);
        }
    }

    #[tokio::test]
    async fn trashed_content_is_found_past_a_read_that_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/456"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        serve(
            &server,
            "/wiki/api/v2/folders/456",
            serde_json::json!({"id": "456", "status": "trashed", "title": "T", "spaceId": "1"}),
        )
        .await;
        let err = removal_target(&api(&server.uri()), "456")
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Folder 456 is in the trash"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_content_read_that_fails_otherwise_is_reported() {
        for response in [
            ResponseTemplate::new(403),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = removal_target(&api(&server.uri()), "456")
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Could not read the restriction on content 456, so nothing was revoked"
            );
            assert_eq!(requested(&server).await.len(), 1);
        }
    }

    #[tokio::test]
    async fn a_restriction_removal_is_not_read_on_server_dc() {
        let server = MockServer::start().await;
        let cloud = api(&server.uri());
        let restriction = cloud
            .resolve_restriction("456", "read", Some(RESTRICTED_USER), None)
            .await
            .unwrap();
        let dc = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        assert!(dc
            .restriction_removal_target("456", &restriction)
            .await
            .is_err());
        assert!(requested(&server).await.is_empty());
    }

    /// rust-works/jiraiya#728: a body is compared by what it says, so a
    /// `localId` filled into ADF is no change, and a storage body is compared
    /// as text.
    #[test]
    fn a_comment_body_is_compared_by_what_it_says() {
        let adf = crate::test_support::paragraph_body("Text.");
        let mut filled = adf.clone();
        filled["content"][0]["attrs"] = serde_json::json!({"localId": ""});
        let (adf, filled) = (adf.to_string(), filled.to_string());
        let edited = crate::test_support::paragraph_body("Other.").to_string();
        assert!(same_comment_body(Some(&adf), Some(&filled)));
        assert!(!same_comment_body(Some(&adf), Some(&edited)));
        assert!(!same_comment_body(Some(&adf), None));
        assert!(same_comment_body(None, None));
        assert!(same_comment_body(Some("<p>a</p>"), Some("<p>a</p>")));
        assert!(!same_comment_body(Some("<p>a</p>"), Some("<p>b</p>")));
    }
}
