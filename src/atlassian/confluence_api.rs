//! Confluence Cloud REST API v2 implementation of [`AtlassianApi`].
//!
//! Uses the Confluence REST API v2 to read and write pages.
//! Pages are fetched with ADF body format and updated with version
//! number increments for optimistic locking.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use anyhow::{Context, Result};
use tokio_util::io::ReaderStream;
use tracing::debug;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_hints;
use crate::atlassian::adf_schema;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::blog_date;
use crate::atlassian::client::{AtlassianClient, AuthService};
use crate::atlassian::confluence_deployment::ConfluenceServerDcGap as Gap;
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_task::{
    date_bound_millis, BoundEnd, ConfluenceTask, ConfluenceTaskEntry, TaskFilter, TaskPage,
    TaskQuery, TaskStatus, TaskStatusChange,
};
use crate::atlassian::confluence_types::{
    check_page_title,
    parse_version_date,
    BlogPostSummary,
    BlogPostSummaryPage,
    ChildPage,
    CommentContainer,
    CommentKind,
    CommentReply,
    ConfluenceAddCommentReplyRequest,
    ConfluenceAddCommentRequest,
    ConfluenceAddInlineCommentRequest,
    ConfluenceAddLabelEntry,
    ConfluenceAddLabelResponse,
    ConfluenceAncestorsResponse,
    ConfluenceAttachment,
    ConfluenceAttachmentEntry,
    ConfluenceAttachmentPage,
    ConfluenceAttachmentsResponse,
    ConfluenceBlogPostEntry,
    ConfluenceBody,
    ConfluenceChildEntry,
    ConfluenceComment,
    ConfluenceCommentDetail,
    ConfluenceCommentEntry,
    ConfluenceCommentVersion,
    ConfluenceContainerEntry,
    ConfluenceContentSpace,
    ConfluenceContentSpaceResponse,
    ConfluenceContentType,
    ConfluenceCreateRequest,
    ConfluenceCreateResponse,
    ConfluenceCreatedComment,
    ConfluenceDatedBlogPost,
    ConfluenceFolder,
    ConfluenceFolderResponse,
    ConfluenceGroup,
    ConfluenceGroupPickerResponse,
    ConfluenceGroupSearchResults,
    ConfluenceLabel,
    ConfluenceLabelEntry,
    ConfluenceListing,
    ConfluenceLongTask,
    ConfluenceLongTaskRaw,
    ConfluenceLongTaskRef,
    // (ConfluenceCommentDetail reuses ConfluenceCommentVersion)
    ConfluencePageResponse,
    ConfluencePageStatus,
    ConfluenceParentResponse,
    ConfluenceParentSpace,
    ConfluenceSpace,
    ConfluenceSpaceDetails,
    ConfluenceSpaceDetailsEntry,
    ConfluenceSpaceEntry,
    ConfluenceSpaceOperation,
    ConfluenceSpaceOperationsResponse,
    ConfluenceSpacePage,
    ConfluenceSpacePageEntry,
    ConfluenceSpacePageSummaryEntry,
    ConfluenceSpacePagesSummaryResponse,
    ConfluenceSpaceResponse,
    ConfluenceSpacesResponse,
    ConfluenceSystemInfo,
    ConfluenceUpdateBody,
    ConfluenceUpdateCommentRequest,
    ConfluenceUpdateRequest,
    ConfluenceUpdateResponse,
    ConfluenceUpdateVersion,
    ConfluenceV1AttachmentEntry,
    ConfluenceV1AttachmentResponse,
    ConfluenceV2ContentState,
    ConfluenceVersionRestoreParams,
    ConfluenceVersionRestoreRequest,
    ConfluenceVersionRestoreResponse,
    ConfluenceVersionsResponse,
    ConfluenceWatchStatus,
    ContentParent,
    CopiedPage,
    CopyDestination,
    CopyOptions,
    CrossSpaceMove,
    FolderAncestor,
    FolderRestore,
    InlineAnchor,
    InlineCommentProperties,
    MovePosition,
    MovedPage,
    NewContentOptions,
    NewFolder,
    PageMetadata,
    PageStatus,
    PageSummary,
    PageSummaryPage,
    PageUpdate,
    PageVersion,
    SinceFilter,
    TitleOptions,
    VersionRestore,
    WatchTarget,
    PAGE_CONTENT_TYPE,
};
use crate::atlassian::delete_target::{
    capitalised, missing_target, missing_target_of, UNREAD_AFTER_ANSWER,
};
use crate::atlassian::editor_draft::EditorDraft;
use crate::atlassian::error::{is_no_api_page, summarize_body, AtlassianError};
use crate::atlassian::inline_comment::{code_block_contains, count_occurrences, selectable_text};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::atlassian::oauth::scopes as oauth_scopes;
use crate::atlassian::query_literal::cql_literal;
use crate::atlassian::request_url::{
    confluence_next_url, list_items, path_segment, query_list, query_value, rest_next_url, url_path,
};
use crate::atlassian::unconfirmed_create::Create;
use crate::atlassian::warnings;

mod analytics;
mod archive;
mod comment_kind;
mod content_state;
mod delete_target;
mod owner;
mod rendered;
mod restrictions;
mod server_dc;
mod templates;

pub use analytics::{
    parse_views_date, ContentViewCounts, ContentViewsReport, StaleContent, StaleQuery, StaleReport,
    StaleType, DEFAULT_SCAN_LIMIT, DEFAULT_STALE_DAYS, DEFAULT_STALE_LIMIT,
};
pub use archive::{archive_ids, ArchivePlan, ArchiveSubject, ARCHIVE_PATH, CANNOT_UNARCHIVE};
pub use content_state::{
    AvailableState, ContentState, PageState, StateChange, StateRequest, StateSource, StateSpelling,
    StateTarget, STATE_CLI, STATE_MCP,
};
pub use delete_target::{
    partition_labels, AttachmentDeleteTarget, CommentDeleteTarget, OnReplies,
    RestrictionRemovalTarget,
};
pub use owner::{owner_unchanged_message, OwnerChange};
pub(crate) use restrictions::content_noun;
pub use templates::TemplatePage;

/// Page size for the ancestors endpoint.
const ANCESTOR_LIMIT: usize = 250;

/// The largest page the v2 space, space-page and attachment listings return.
const MAX_PAGE_LIMIT: u32 = 250;

/// The most labels Confluence adds in one request.
const LABELS_PER_REQUEST: usize = 20;

/// The largest page the group picker returns.
const GROUP_PAGE_LIMIT: usize = 200;

/// How often [`ConfluenceApi::wait_for_long_task`] polls by default.
pub const LONG_TASK_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// How long the CLI waits for a long-running task by default before giving up.
pub const LONG_TASK_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Whether `value` has the shape of a group ID: a UUID
/// (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, hexadecimal).
fn looks_like_group_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// The user or group a content restriction applies to, as the restriction
/// API addresses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestrictionSubject {
    /// A user, by account ID.
    User(String),
    /// A group, resolved to its ID and name.
    Group(ConfluenceGroup),
}

impl RestrictionSubject {
    /// Names the subject in a message: `user ID` or `group NAME (ID)`.
    pub fn label(&self) -> String {
        match self {
            Self::User(account_id) => format!("user {account_id}"),
            Self::Group(group) => format!("group {} ({})", group.name, group.id),
        }
    }

    /// The group, when the subject is one.
    pub fn group(&self) -> Option<&ConfluenceGroup> {
        match self {
            Self::User(_) => None,
            Self::Group(group) => Some(group),
        }
    }
}

/// A content restriction whose subject has been resolved, ready to grant or
/// revoke with [`ConfluenceApi::grant_restriction`] or
/// [`ConfluenceApi::revoke_restriction`].
#[derive(Debug, Clone)]
pub struct ResolvedRestriction {
    /// The `byOperation` URL that grants or revokes it.
    url: String,
    /// The user or group it applies to.
    pub subject: RestrictionSubject,
}

impl ResolvedRestriction {
    /// The URL that grants or revokes it.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

/// The page size to ask for to honour `limit`, where 0 asks for everything.
const fn page_limit(limit: u32) -> u32 {
    if limit == 0 {
        MAX_PAGE_LIMIT
    } else {
        limit
    }
}

/// Builds an `anyhow::Error` for a non-success Confluence write/update/create
/// response.
///
/// On HTTP 500, runs [`adf_schema::validate_document`] against the submitted
/// ADF payload and, if a violation is found, returns
/// [`AtlassianError::ApiRequestFailedWithDiagnosis`] with the first violation
/// and a matching hint from [`adf_hints::hint_for`]. All other status codes
/// (and 500 responses with no detected violation) fall back to the existing
/// [`AtlassianError::ApiRequestFailed`] format.
fn confluence_write_error(status: u16, body: String, body_adf: &AdfDocument) -> anyhow::Error {
    if status == 500 {
        if let Some(violation) = adf_schema::validate_document(body_adf).into_iter().next() {
            let hint = adf_hints::hint_for(&violation).map(str::to_string);
            return AtlassianError::ApiRequestFailedWithDiagnosis {
                body,
                diagnosis: violation,
                hint,
            }
            .into();
        }
    }
    AtlassianError::ApiRequestFailed { status, body }.into()
}

/// What a create of a page or blog post that got no answer is checked by.
/// Confluence lists no drafts, so a draft is looked for in the editor.
fn new_content_create(
    content_type: ConfluenceContentType,
    space_key: &str,
    title: &str,
    status: PageStatus,
) -> Create {
    if status == PageStatus::Draft {
        return Create::new(
            format!(
                "The draft {content_type} {title:?} may have been created in space {space_key}"
            ),
            "among your drafts in Confluence, as jiraiya cannot list drafts",
        );
    }
    let check = match content_type {
        ConfluenceContentType::Page => format!(
            "with `confluence space pages {space_key} --sort=-created-date` (MCP: \
             `confluence_space_pages` with `sort: -created-date`)"
        ),
        ConfluenceContentType::BlogPost => format!(
            "with `confluence blog list --space {space_key} --sort=-created-date` (MCP: \
             `confluence_blog_list` with `space: {space_key}` and `sort: -created-date`)"
        ),
    };
    Create::new(
        format!("The {content_type} {title:?} may have been created in space {space_key}"),
        check,
    )
}

/// What a footer or inline comment that got no answer is checked by.
fn new_comment_create(content_type: ConfluenceContentType, id: &str, kind: CommentKind) -> Create {
    let (blog_flag, blog_param) = match content_type {
        ConfluenceContentType::Page => ("", ""),
        ConfluenceContentType::BlogPost => (" --blog", "`blog: true`, "),
    };
    Create::new(
        format!("The {kind} comment may have been added to {content_type} {id}"),
        format!(
            "with `confluence comment list {id}{blog_flag} --kind {kind} --limit 0` (MCP: \
             `confluence_comment_list` with {blog_param}`kind: {kind}` and `limit: 0`)"
        ),
    )
}

/// What a folder create that got no answer is checked by. A folder created
/// without a parent is under the space's home page, which is one of the roots
/// of the space.
fn new_folder_create(folder: &NewFolder) -> Create {
    let space_key = &folder.space_key;
    let check = match &folder.parent_id {
        Some(parent) => format!("with `confluence children {parent}` (MCP: `confluence_children`)"),
        None => format!(
            "under the space's home page with `confluence children --space {space_key} \
             --recursive --max-depth 2` (MCP: `confluence_children` with `recursive: true` and \
             `max_depth: 2`)"
        ),
    };
    Create::new(
        format!(
            "The folder {:?} may have been created in space {space_key}",
            folder.title
        ),
        check,
    )
}

/// Reads the new comment's ID from a successful create-comment response.
async fn created_comment_id(response: reqwest::Response) -> Result<String> {
    let created: ConfluenceCreatedComment =
        AtlassianClient::parse_json(response, "Failed to parse the created Confluence comment")
            .await?;
    Ok(created.id)
}

/// Reads the new comment's ID from a successful create-comment response, or
/// `None` when the response does not name it. The comment was made either
/// way, so a missing ID must not read as a failure that invites a retry.
async fn created_comment_id_if_named(response: reqwest::Response) -> Option<String> {
    created_comment_id(response)
        .await
        .inspect_err(|err| debug!(error = %err, "Confluence did not name the new comment"))
        .ok()
}

/// Whether an update was rejected because its version number does not follow
/// the page's current one.
fn is_version_conflict(status: u16, body: &str) -> bool {
    status == 409 && body.to_ascii_lowercase().contains("version")
}

/// What an HTTP 409 to `update`, a restore from the trash, which gives no
/// reason of its own, is told as (rust-works/jiraiya#664).
fn trash_restore_refused(update: &PageUpdate) -> String {
    let (noun, holder) = match update.content_type {
        ConfluenceContentType::Page => ("page", "another page of the space"),
        ConfluenceContentType::BlogPost => (
            "blog post",
            "another blog post of the space published on the same date",
        ),
    };
    format!(
        "Confluence refused to restore {noun} {} from the trash (HTTP 409) without saying why, \
         and nothing was restored. It answers so when the title the {noun} would come back with, \
         {:?}, is held by {holder}: if so, rename that {noun} or move it to the trash, then \
         restore again",
        update.page_id, update.title
    )
}

/// Why a title `holder` has in space `space_key` cannot be taken, completing
/// "the title ...".
fn held_by(space_key: &str, holder: &PageSummary) -> String {
    let archived = if holder.status == "archived" {
        "archived "
    } else {
        ""
    };
    format!(
        "is taken in space {space_key}: {archived}page {} is titled {:?}, and Confluence allows \
         one page per title in a space, ignoring case",
        holder.id, holder.title
    )
}

/// What a parent of content type `kind` is called when it cannot have a page
/// or folder under it: a blog post, comment or attachment. Confluence answers
/// a create under a blog post with HTTP 500 (found live for #584); the other
/// two are refused for the same reason, not tried. `None` for every other
/// type, which is left to the create.
fn childless_kind(kind: &str) -> Option<&'static str> {
    [
        ("blogpost", "a blog post"),
        ("comment", "a comment"),
        ("attachment", "an attachment"),
    ]
    .into_iter()
    .find(|(name, _)| kind.eq_ignore_ascii_case(name))
    .map(|(_, noun)| noun)
}

/// The error for `title`, which `holder` already has in space `space_key`.
fn title_taken(title: &str, space_key: &str, holder: &PageSummary) -> anyhow::Error {
    anyhow::anyhow!(
        "The title {title:?} {}. Choose another title",
        held_by(space_key, holder)
    )
}

/// The error for blog post `title`, which blog post `holder` of the same
/// publication `date` already has in space `space_key`.
fn blog_title_taken(
    title: &str,
    space_key: &str,
    date: jiff::civil::Date,
    holder: &ConfluenceDatedBlogPost,
) -> anyhow::Error {
    anyhow::anyhow!(
        "The title {title:?} {}. Choose another title",
        blog_held_by(space_key, date, holder)
    )
}

/// Why a title blog post `holder`, published on `date`, has in space
/// `space_key` cannot be taken by another blog post of that date, completing
/// "the title ...".
fn blog_held_by(
    space_key: &str,
    date: jiff::civil::Date,
    holder: &ConfluenceDatedBlogPost,
) -> String {
    format!(
        "is taken in space {space_key} on {date}: blog post {} of that date is titled {:?}, and \
         Confluence allows one blog post per title a day in a space, ignoring case",
        holder.id, holder.title
    )
}

/// The content a title must be free among for a page or blog post to become
/// current.
#[derive(Debug)]
enum TitleScope {
    /// The current and archived pages of the space.
    Pages,
    /// The current blog posts of the space published on a date, or why that
    /// date could not be told.
    BlogPosts(Result<jiff::civil::Date, String>),
}

impl TitleScope {
    /// The blog posts of the date in the web link of blog post `post`.
    fn of_link(post: &ConfluencePageResponse) -> Self {
        Self::BlogPosts(
            post.link_date()
                .ok_or_else(|| "the blog post's web link carries no date".to_string()),
        )
    }
}

/// The ancestors read of some content.
struct AncestorWalk {
    /// From the highest one read down to the parent.
    ancestors: Vec<FolderAncestor>,
    /// Whether nothing is above the highest one.
    reaches_top: bool,
}

/// The content type of a [`ChildPage`] that is a folder.
const FOLDER_CONTENT_TYPE: &str = "folder";

/// The content types of the page tree, each with the v2 collection serving it.
const TREE_COLLECTIONS: [(&str, &str); 6] = [
    ("page", "pages"),
    ("folder", "folders"),
    ("whiteboard", "whiteboards"),
    ("database", "databases"),
    ("embed", "embeds"),
    ("slide", "slides"),
];

/// Content types, each with the v2 collection serving it, whose published read
/// is asked before the v1 content resource ([`ConfluenceApi::read_v2_content`]).
type V2Reads = &'static [(&'static str, &'static str)];

/// The reads for what a page or folder can go under, or be moved.
const TREE_READS: V2Reads = &[("page", "pages"), ("folder", "folders")];

/// The reads for telling whether content whose restrictions are not found is in
/// the trash.
const TRASHABLE_READS: V2Reads = &[
    ("page", "pages"),
    ("blogpost", "blogposts"),
    ("folder", "folders"),
];

/// The reads for content that may be a draft taking attachments.
const DRAFT_READS: V2Reads = &[("page", "pages"), ("blogpost", "blogposts")];

/// The reads for naming content already known to be no page or blog post.
const NAMING_READS: V2Reads = &[("folder", "folders")];

/// The reads for telling what an ID is once it is no page's and no container's
/// that could be read: it may still be a blog post's.
const BLOG_READS: V2Reads = &[("blogpost", "blogposts")];

/// The v2 collections of the content that can hold attachments, the usual one
/// first.
const ATTACHMENT_COLLECTIONS: [&str; 3] = ["pages", "blogposts", "custom-content"];

/// The v2 collection serving content of `content_type`, for the content of the
/// page tree other than pages.
fn container_collection(content_type: Option<&str>) -> Option<&'static str> {
    let content_type = content_type?;
    TREE_COLLECTIONS
        .iter()
        .find(|(known, _)| *known != PAGE_CONTENT_TYPE && *known == content_type)
        .map(|(_, collection)| *collection)
}

/// The title and parent read back of a moved container, or, when its own read
/// was refused for the scopes of an OAuth login, as it is by default for a
/// whiteboard, database or embed: the title the read of its type and space gave
/// and the last of the ancestors, when both are known.
fn recover_moved_item(
    item: Result<(String, Option<String>)>,
    read_title: Option<String>,
    ancestors: Option<&Vec<String>>,
) -> Result<(String, Option<String>)> {
    match (item, read_title, ancestors) {
        (Err(error), Some(title), Some(ancestors)) if is_scope_mismatch(&error) => {
            Ok((title, ancestors.last().cloned()))
        }
        (item, _, _) => item,
    }
}

/// What a move read about its content before moving it.
struct MoveSource {
    /// Its type, when it could be read.
    content_type: Option<String>,
    /// The key of the space it is in, or why that could not be read.
    space_key: Result<String>,
}

/// Which of the two items a move names.
#[derive(Clone, Copy)]
enum MoveRole {
    /// What moves.
    Source,
    /// What it moves under, before or after.
    Target,
}

/// What a move's messages call content of `content_type`.
fn move_noun(content_type: Option<&str>) -> &str {
    match content_type {
        Some("blogpost") => "blog post",
        Some(content_type) => content_type,
        None => "content",
    }
}

/// Fails when a move names content that Confluence does not move, or move
/// anything relative to: a blog post, and content in the trash. Confluence
/// answers such a move as if the content did not exist.
fn ensure_movable(
    content: &ConfluenceContentSpaceResponse,
    role: MoveRole,
    id: &str,
) -> Result<()> {
    let noun = move_noun(content.content_type.as_deref());
    if content.content_type.as_deref() == Some("blogpost") {
        match role {
            MoveRole::Source => anyhow::bail!(
                "Move failed: {id} is a blog post, which Confluence cannot move. Nothing was \
                 moved."
            ),
            MoveRole::Target => anyhow::bail!(
                "Move failed: target {id} is a blog post, and Confluence moves nothing under, \
                 before or after one. Name a page or folder. Nothing was moved."
            ),
        }
    }
    if content.status.as_deref() == Some("trashed") {
        match role {
            MoveRole::Source => anyhow::bail!(
                "Move failed: {noun} {id} is in the trash. Restore it first. Nothing was moved."
            ),
            MoveRole::Target => anyhow::bail!(
                "Move failed: target {noun} {id} is in the trash. Name a target that is not. \
                 Nothing was moved."
            ),
        }
    }
    Ok(())
}

/// Confluence's reason for refusing a move: the `message` of its v1 error
/// body, without the name of the Java exception in front of it.
fn move_refusal_reason(body: &str) -> Option<String> {
    let error: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = error.get("message")?.as_str()?;
    let reason = match message.split_once("Exception: ") {
        Some((class, reason)) if class.starts_with("com.atlassian.") => reason,
        _ => message,
    }
    .trim();
    if reason.is_empty() {
        return None;
    }
    let stop = if reason.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    Some(format!("{reason}{stop}"))
}

/// Whether an API error says the resource does not exist.
fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 404, .. })
    )
}

/// Whether `error` is `410 Gone`, which third parties report the unpublished v1
/// content read to answer an OAuth login (rust-works/jiraiya#759).
fn is_gone(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 410, .. })
    )
}

/// Whether `error` says the scopes of an OAuth token do not cover the request.
fn is_scope_mismatch(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::OAuthScopeMismatch(_))
    )
}

/// A content type whose read [`ConfluenceApi::find_container`] was refused for
/// the scopes of an OAuth login.
struct UnreadContainer {
    content_type: &'static str,
    collection: &'static str,
    refusal: anyhow::Error,
}

/// `items` as a list in a sentence, `or` or `and` before the last.
fn sentence_list(items: &[String], last: &str) -> String {
    match items {
        [others @ .., end] if !others.is_empty() => {
            format!("{} {last} {end}", others.join(", "))
        }
        _ => items.concat(),
    }
}

/// Whether `error` is a request Confluence would not answer for this caller:
/// one for something not found or not to be viewed, or beyond the scopes of
/// an OAuth token.
fn is_refusal(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(
            AtlassianError::ApiRequestFailed {
                status: 401 | 403 | 404,
                ..
            } | AtlassianError::OAuthScopeMismatch(_)
        )
    )
}

/// What a caller says to do with an ID that is not the content it asked for.
///
/// The advice is in the caller's own spelling (a CLI flag or command, or an
/// MCP parameter or tool). Given to [`ConfluenceApi::hint_content_type`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentTypeHint {
    /// What to do with a blog post's ID that was read as a page's.
    pub blog_post: &'static str,
    /// What to do with a page's ID that was read as a blog post's.
    pub page: &'static str,
    /// What to do with a folder's ID.
    pub folder: &'static str,
    /// What to do with the ID of anything else.
    pub other: OtherContentAdvice,
}

impl ContentTypeHint {
    /// The advice for an ID that is `content_type` content.
    fn advice(self, content_type: ConfluenceContentType) -> &'static str {
        match content_type {
            ConfluenceContentType::Page => self.page,
            ConfluenceContentType::BlogPost => self.blog_post,
        }
    }

    /// The advice for an ID that is `kind` content.
    fn advice_for(self, kind: OtherContent) -> &'static str {
        match kind {
            OtherContent::Folder => self.folder,
            OtherContent::Whiteboard
            | OtherContent::Database
            | OtherContent::Embed
            | OtherContent::Slide => self.other.unreadable,
            OtherContent::Attachment => self.other.attachment,
            OtherContent::Comment => self.other.comment,
        }
    }
}

/// The part of a [`ContentTypeHint`] for the content that is neither a page, a
/// blog post nor a folder. It differs only between the CLI and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherContentAdvice {
    /// What to do with a whiteboard, database, embed or slide, none of which
    /// jiraiya reads.
    pub unreadable: &'static str,
    /// What to do with an attachment's ID.
    pub attachment: &'static str,
    /// What to do with a comment's ID.
    pub comment: &'static str,
}

/// [`OtherContentAdvice`] in the CLI's spelling.
const OTHER_CLI: OtherContentAdvice = OtherContentAdvice {
    unreadable: "jiraiya cannot read, edit or delete one, but `confluence children` lists what \
                 is under it",
    attachment: "give an attachment's ID to `confluence attachment download` or `delete`",
    comment: "give a comment's ID to `confluence comment replies`, `reply`, `edit` or `delete`",
};

/// [`OtherContentAdvice`] in MCP's spelling.
const OTHER_MCP: OtherContentAdvice = OtherContentAdvice {
    unreadable: "jiraiya cannot read, edit or delete one, but `confluence_children` lists what \
                 is under it",
    attachment: "give an attachment's ID to `confluence_attachment_download` or \
                 `confluence_attachment_delete`",
    comment: "give a comment's ID to `confluence_comment_replies`, `confluence_comment_reply`, \
              `confluence_comment_edit` or `confluence_comment_delete`",
};

/// What Confluence says of an ID that is not, or may not be, the content type
/// it was asked for as.
enum OtherTarget {
    /// It is something else: what to say of it.
    Is(String),
    /// Confluence's answer does not say: the advice, as a possibility.
    MayBe(String),
    /// It is nothing there is advice for.
    Unnamed,
}

/// Content that is neither a page nor a blog post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OtherContent {
    Folder,
    Whiteboard,
    Database,
    Embed,
    Slide,
    Attachment,
    Comment,
}

impl OtherContent {
    /// The content whose type Confluence calls `name`, or `None` for a page,
    /// a blog post and a type not listed here.
    fn from_type(name: &str) -> Option<Self> {
        Some(match name {
            "folder" => Self::Folder,
            "whiteboard" => Self::Whiteboard,
            "database" => Self::Database,
            "embed" => Self::Embed,
            "slide" => Self::Slide,
            "attachment" => Self::Attachment,
            "comment" => Self::Comment,
            _ => return None,
        })
    }

    /// The name of this content in messages, with its article.
    fn described(self) -> &'static str {
        match self {
            Self::Folder => "a folder",
            Self::Whiteboard => "a whiteboard",
            Self::Database => "a database",
            Self::Embed => "an embed",
            Self::Slide => "a slide",
            Self::Attachment => "an attachment",
            Self::Comment => "a comment",
        }
    }
}

/// The hint of a CLI command that reads a blog post when given `--blog`.
pub const BLOG_FLAG_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "pass `--blog` for a blog post",
    page: "drop `--blog` for a page",
    folder: "use `confluence folder get` or `confluence children` for a folder",
    other: OTHER_CLI,
};

/// The hint of an MCP tool that reads a blog post when given `blog: true`.
pub const BLOG_FLAG_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "pass `blog: true` for a blog post",
    page: "drop `blog: true` for a page",
    folder: "use `confluence_folder_get` or `confluence_children` for a folder",
    other: OTHER_MCP,
};

/// The hint of `confluence label`, which takes a page's ID without `--blog`
/// and a blog post's with or without it: see [`ConfluenceApi::find_labels`].
pub const LABELS_CLI: ContentTypeHint = ContentTypeHint {
    folder: "jiraiya labels only pages and blog posts (`confluence folder get` shows a folder)",
    ..BLOG_FLAG_CLI
};

/// The hint of `confluence status`, which takes a page's ID without `--blog`
/// and a blog post's with or without it: see
/// [`ConfluenceApi::find_page_or_blog_post`].
pub const STATUS_CLI: ContentTypeHint = ContentTypeHint {
    folder: "jiraiya reads and changes the status of pages and blog posts only (`confluence \
             folder get` shows a folder)",
    ..BLOG_FLAG_CLI
};

/// The hint of the `confluence_status_*` tools: see [`STATUS_CLI`].
pub const STATUS_MCP: ContentTypeHint = ContentTypeHint {
    folder: "jiraiya reads and changes the status of pages and blog posts only \
             (`confluence_folder_get` shows a folder)",
    ..BLOG_FLAG_MCP
};

/// The hint of `confluence archive`, which takes pages only.
pub const ARCHIVE_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "only pages can be archived",
    page: "only pages can be archived",
    folder: "only pages can be archived (`confluence folder get` shows a folder)",
    other: OTHER_CLI,
};

/// The hint of the `confluence_archive` tool: see [`ARCHIVE_CLI`].
pub const ARCHIVE_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "only pages can be archived",
    page: "only pages can be archived",
    folder: "only pages can be archived (`confluence_folder_get` shows a folder)",
    other: OTHER_MCP,
};

/// The hint of the `confluence_label_*` tools: see [`LABELS_CLI`].
pub const LABELS_MCP: ContentTypeHint = ContentTypeHint {
    folder: "jiraiya labels only pages and blog posts (`confluence_folder_get` shows a folder)",
    ..BLOG_FLAG_MCP
};

/// The hint of `confluence download`, with or without `--blog`. Without it a
/// download takes a folder or other container as its root, so one named then
/// is trashed or archived.
pub const DOWNLOAD_CLI: ContentTypeHint = ContentTypeHint {
    folder: "only a current folder is downloaded, and without `--blog`",
    other: OtherContentAdvice {
        unreadable: "only a current one is downloaded, and without `--blog`",
        ..OTHER_CLI
    },
    ..BLOG_FLAG_CLI
};

/// The hint of the `confluence_download` tool: see [`DOWNLOAD_CLI`].
pub const DOWNLOAD_MCP: ContentTypeHint = ContentTypeHint {
    folder: "only a current folder is downloaded, and without `blog: true`",
    other: OtherContentAdvice {
        unreadable: "only a current one is downloaded, and without `blog: true`",
        ..OTHER_MCP
    },
    ..BLOG_FLAG_MCP
};

/// The hint of `confluence attachment list` and `upload`, which take a page's
/// ID and a blog post's alike: given to
/// [`ConfluenceApi::hint_page_or_blog_post`].
pub const ATTACHMENTS_CLI: ContentTypeHint = ContentTypeHint {
    folder: "a folder holds no attachments (`confluence folder get` shows it)",
    ..BLOG_FLAG_CLI
};

/// The hint of the `confluence_attachment_list` and
/// `confluence_attachment_upload` tools: see [`ATTACHMENTS_CLI`].
pub const ATTACHMENTS_MCP: ContentTypeHint = ContentTypeHint {
    folder: "a folder holds no attachments (`confluence_folder_get` shows it)",
    ..BLOG_FLAG_MCP
};

/// The hint of `confluence read` and `confluence blog read`.
pub const READ_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog read` for a blog post",
    page: "use `confluence read` for a page",
    folder: "use `confluence folder get` for a folder, or `confluence children` to list what it \
             holds",
    other: OTHER_CLI,
};

/// The hint of `confluence write` and `confluence blog write`.
pub const WRITE_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog write` for a blog post",
    page: "use `confluence write` for a page",
    folder: "a folder has no body (`confluence folder get` shows it)",
    other: OTHER_CLI,
};

/// The hint of the `confluence_read` and `confluence_blog_read` tools, and of
/// the `confluence://` resource.
pub const READ_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_read` for a blog post",
    page: "use `confluence_read` for a page",
    folder: "use `confluence_folder_get` for a folder, or `confluence_children` to list what it \
             holds",
    other: OTHER_MCP,
};

/// The hint of the `confluence_read_to_file` and
/// `confluence_blog_read_to_file` tools.
pub const READ_TO_FILE_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_read_to_file` for a blog post",
    page: "use `confluence_read_to_file` for a page",
    ..READ_MCP
};

/// The hint of the `confluence_write` and `confluence_blog_write` tools.
pub const WRITE_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_write` for a blog post",
    page: "use `confluence_write` for a page",
    folder: "a folder has no body (`confluence_folder_get` shows it)",
    other: OTHER_MCP,
};

/// The hint of `confluence patch` and `confluence blog patch`.
pub const PATCH_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog patch` for a blog post",
    page: "use `confluence patch` for a page",
    ..WRITE_CLI
};

/// The hint of the `confluence_patch` and `confluence_blog_patch` tools.
pub const PATCH_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_patch` for a blog post",
    page: "use `confluence_patch` for a page",
    ..WRITE_MCP
};

/// The hint of `confluence edit` and `confluence blog edit`.
pub const EDIT_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog edit` for a blog post",
    page: "use `confluence edit` for a page",
    ..WRITE_CLI
};

/// The hint of `confluence delete` and `confluence blog delete`.
pub const DELETE_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog delete` for a blog post",
    page: "use `confluence delete` for a page",
    folder: "use `confluence folder delete` for a folder, which only moves it to the trash",
    other: OTHER_CLI,
};

/// The hint of `confluence publish` and `confluence blog publish`.
pub const PUBLISH_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog publish` for a blog post",
    page: "use `confluence publish` for a page",
    folder: "a folder has no draft to publish (`confluence folder get` shows it)",
    other: OTHER_CLI,
};

/// The hint of `confluence set-owner`.
pub const OWNER_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "the API cannot change the owner of a blog post",
    page: "use `confluence set-owner` for a page",
    folder: "this command changes the owner of a page, not of a folder",
    other: OTHER_CLI,
};

/// The hint of `confluence restore` and `confluence blog restore`.
pub const RESTORE_CLI: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence blog restore` for a blog post",
    page: "use `confluence restore` for a page",
    folder: "`confluence folder restore` brings a folder back from the trash, and a folder has \
             no earlier version to restore",
    other: OTHER_CLI,
};

/// The hint of the `confluence_delete` and `confluence_blog_delete` tools.
pub const DELETE_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_delete` for a blog post",
    page: "use `confluence_delete` for a page",
    folder: "use `confluence_folder_delete` for a folder, which only moves it to the trash",
    other: OTHER_MCP,
};

/// The hint of the `confluence_publish` and `confluence_blog_publish` tools.
pub const PUBLISH_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_publish` for a blog post",
    page: "use `confluence_publish` for a page",
    folder: "a folder has no draft to publish (`confluence_folder_get` shows it)",
    other: OTHER_MCP,
};

/// The hint of the `confluence_set_owner` tool.
pub const OWNER_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "the API cannot change the owner of a blog post",
    page: "use `confluence_set_owner` for a page",
    folder: "this tool changes the owner of a page, not of a folder",
    other: OTHER_MCP,
};

/// The hint of the `confluence_restore` and `confluence_blog_restore` tools.
pub const RESTORE_MCP: ContentTypeHint = ContentTypeHint {
    blog_post: "use `confluence_blog_restore` for a blog post",
    page: "use `confluence_restore` for a page",
    folder: "`confluence_folder_restore` brings a folder back from the trash, and a folder has \
             no earlier version to restore",
    other: OTHER_MCP,
};

/// Whether a failed request of one content type may have failed because its
/// ID is something else's. Confluence answers a page request for a blog post's
/// or a folder's ID, and a blog post request for a page's, with a 404, or with
/// a 400 ("Invalid input") for the comment listings. An answer that no
/// Atlassian API serves the address is not one.
fn may_be_another_content_type(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400 | 404, body }) if !is_no_api_page(body)
    )
}

/// Whether listed content is current. Listings that report no status list only
/// current content.
fn is_current(status: Option<&str>) -> bool {
    status.is_none_or(|status| status == "current")
}

/// Called before request `index` of `removal` of content `id`, which `what`
/// names, and again as that request is handed on to be sent
/// ([`AtlassianClient::delete_checked`]): fails with [`Cancelled`] rather
/// than send it, when a stop is requested ([`interrupt::requested`]) and
/// `removal` ends in deleting the content permanently.
///
/// A move to the trash and then a purge sends neither request once the stop is
/// requested. After the move, the content is left in the trash, from which it
/// can still be restored (rust-works/jiraiya#625); the error says so, with the
/// `parent` it had (see [`former_parent_note`]). A purge of trashed content and
/// the discard of a draft are one request each, but are not sent either, since
/// nothing brings the content back (rust-works/jiraiya#661). A move to the
/// trash alone is sent, as other changes of one request are.
fn ensure_removal_not_stopped(
    removal: ContentRemoval,
    index: usize,
    what: &str,
    id: &str,
    parent: Option<&ContentParent>,
) -> Result<()> {
    if removal == ContentRemoval::Trash || !interrupt::requested() {
        return Ok(());
    }
    let detail = match removal {
        ContentRemoval::Purge => {
            format!("{NOTHING_SUBMITTED}: {what} {id} was not purged and is still in the trash")
        }
        ContentRemoval::Discard => {
            format!("{NOTHING_SUBMITTED}: {what} {id} was not discarded and is still a draft")
        }
        ContentRemoval::TrashThenPurge if index > 0 => {
            let note = former_parent_note(ContentRemoval::Trash, parent)
                .map(|note| format!(". {note}"))
                .unwrap_or_default();
            format!(
                "The request was cancelled, so jiraiya sent no further request: {what} {id} was \
                 moved to the trash and not purged{note}"
            )
        }
        ContentRemoval::Trash | ContentRemoval::TrashThenPurge => NOTHING_SUBMITTED.to_string(),
    };
    Err(Cancelled(detail).into())
}

/// The `path` a dry run shows for a request to `url`: all that follows the
/// host, so on Server and Data Center it keeps any context path the instance
/// URL has.
pub(crate) fn request_path(url: &str) -> String {
    url_path(url).unwrap_or(url).to_string()
}

/// An empty ADF document, as a request body.
const EMPTY_ADF: &str = r#"{"version":1,"type":"doc","content":[]}"#;

/// Where Confluence puts a page it restores from the trash, as a restore says
/// it. It ignores a parent sent with the restore.
pub const RESTORED_PAGE_PLACE: &str =
    "Confluence puts it under the space's home page, wherever it was before.";

/// The parent a deleted page had, for the result of the delete.
///
/// There is one only when `removal` moves the page to the trash from under
/// `parent`: the trash does not keep the parent, so this is the last chance to
/// report it. Content that is purged or discarded cannot be restored, and a
/// blog post has no parent.
pub fn former_parent_note(
    removal: ContentRemoval,
    parent: Option<&ContentParent>,
) -> Option<String> {
    let parent = parent.filter(|_| removal == ContentRemoval::Trash)?;
    Some(format!(
        "It was under {parent}; a restore from the trash puts it under the space's home page."
    ))
}

/// Where the pages and folders under a page go when it is deleted: they are
/// not deleted with it. Made by [`ConfluenceApi::children_move`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildrenMove {
    /// The deleted page's parent, as `page 123`, or the top level of the
    /// space.
    to: String,
    /// Whether the page goes to the trash, so that it can be restored.
    restorable: bool,
}

impl ChildrenMove {
    /// The sentence a question about the delete says.
    pub fn when_asked(&self) -> String {
        let restore = if self.restorable {
            ", and a restore does not move them back"
        } else {
            ""
        };
        format!(
            "Any pages and folders under it are not deleted: they move up to {}{restore}.",
            self.to
        )
    }

    /// The sentence a dry run of the delete says.
    pub fn in_a_dry_run(&self) -> String {
        let restore = if self.restorable {
            ", and a restore would not move them back"
        } else {
            ""
        };
        format!(
            "Any pages and folders under it would move up to {}, not be deleted{restore}.",
            self.to
        )
    }
}

/// What [`ConfluenceApi::removal_subject`] reads of a page or blog post
/// before its delete is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalSubject {
    /// The title.
    pub title: String,
    /// The status; `current` when Confluence does not say.
    pub status: String,
    /// The version number, when Confluence says.
    pub version: Option<u32>,
    /// The page or folder it sits under, which is not read on Server and Data
    /// Center.
    pub parent: Option<ContentParent>,
    /// Whether it is a live doc, whose body can change without a new version.
    /// Server and Data Center have none.
    pub live_doc: bool,
}

/// What [`ConfluenceApi::held_content`] reads of a page or blog post.
#[derive(Debug, Clone)]
pub(crate) struct HeldContent {
    pub(crate) title: String,
    pub(crate) status: String,
    /// The ADF body, as a string of JSON.
    pub(crate) body: Option<String>,
}

/// An update that makes page `id` current, carrying `title`, the ADF `body`
/// and `version`.
fn status_update(id: &str, title: String, body: String, version: u32) -> ConfluenceUpdateRequest {
    ConfluenceUpdateRequest {
        id: id.to_string(),
        status: PageStatus::Current.as_str().to_string(),
        title,
        body: ConfluenceUpdateBody {
            representation: "atlas_doc_format".to_string(),
            value: body,
        },
        version: ConfluenceUpdateVersion {
            number: version,
            message: None,
        },
        owner_id: None,
    }
}

/// The path, relative to the site, of the v1 endpoint that restores a
/// version of page `id`.
pub fn version_restore_path(id: &str) -> Result<String> {
    Ok(format!(
        "/wiki/rest/api/content/{}/version",
        path_segment("page ID", id)?
    ))
}

/// Refuses to discard page or blog post `id`, whose status is `status`,
/// unless it is a draft that has never been published. Confluence cannot
/// discard the unpublished changes of published content.
pub fn ensure_discardable(
    content_type: ConfluenceContentType,
    id: &str,
    status: &str,
) -> Result<()> {
    let what = content_type.capitalized();
    match status {
        "draft" => Ok(()),
        "current" => anyhow::bail!(
            "{what} {id} is published, so it is not discarded: only a draft that has never been \
             published can be, and Confluence cannot discard a published {content_type}'s \
             unpublished changes. Delete the {content_type} to move it to the trash"
        ),
        other => anyhow::bail!(
            "{what} {id} is {other}, not a draft: only a draft that has never been published can be \
             discarded"
        ),
    }
}

/// What [`ConfluenceApi::check_new_content`] found: the space, and any check
/// it could not make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewContentCheck {
    /// The ID of the space the content would be created in.
    pub space_id: String,
    /// Why the title was not checked against the space, when it was not: a
    /// blog post whose publication date cannot be told. A dry run reports it
    /// as a warning, as the real create may still be refused.
    pub unchecked: Option<String>,
}

/// What deleting a page or blog post does, decided by its status before
/// anything is sent.
///
/// The v2 API deletes each kind of content its own way: a purge applies only
/// to trashed content, so current content is trashed first and then purged;
/// content already in the trash can only be purged; and a draft that has
/// never been published is deleted permanently (`draft=true`) rather than
/// moved to the trash. The delete itself, its dry run and its confirmation
/// question all work from the same plan, so they cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentRemoval {
    /// `DELETE` moves the content to the trash.
    Trash,
    /// `DELETE` moves the content to the trash, then `DELETE ?purge=true`
    /// deletes it permanently.
    TrashThenPurge,
    /// `DELETE ?purge=true` deletes trashed content permanently.
    Purge,
    /// `DELETE ?draft=true` discards a draft that has never been published:
    /// it is deleted permanently, not moved to the trash.
    Discard,
}

impl ContentRemoval {
    /// Plans deleting page or blog post `id`, whose status is `status`: with
    /// `draft`, discarding it, and with `purge`, deleting it permanently.
    ///
    /// Refuses `draft` with `purge`, a draft without `draft`, a trashed item
    /// without `purge`, and with `draft` anything that is not a draft (see
    /// [`ensure_discardable`]).
    pub fn plan(
        content_type: ConfluenceContentType,
        id: &str,
        status: &str,
        purge: bool,
        draft: bool,
    ) -> Result<Self> {
        if draft && purge {
            anyhow::bail!(
                "`draft` and `purge` cannot be combined: a discarded draft is deleted permanently"
            );
        }
        if draft {
            ensure_discardable(content_type, id, status)?;
            return Ok(Self::Discard);
        }
        let what = content_type.capitalized();
        match (status, purge) {
            ("draft", _) => anyhow::bail!(
                "{what} {id} is a draft that has never been published, so it was not deleted: \
                 discard it with `--draft` (`draft: true` over MCP), which deletes it \
                 permanently rather than moving it to the trash"
            ),
            ("trashed", false) => anyhow::bail!(
                "{what} {id} is already in the trash; pass --purge (MCP: `purge`) to delete it \
                 permanently"
            ),
            ("trashed", true) => Ok(Self::Purge),
            (_, false) => Ok(Self::Trash),
            (_, true) => Ok(Self::TrashThenPurge),
        }
    }

    /// Plans deleting attachment `id`, whose status is `status` (current when
    /// Confluence does not say): with `purge`, deleting it permanently.
    ///
    /// A purge applies only to a trashed attachment (Cloud answers one of a
    /// current attachment with a 404, rust-works/jiraiya#560), so any other
    /// is trashed first. One already in the trash is refused without `purge`:
    /// there is nothing left to move there, and Confluence Cloud would answer
    /// the `DELETE` with success (rust-works/jiraiya#494).
    pub(crate) fn plan_attachment(id: &str, status: Option<&str>, purge: bool) -> Result<Self> {
        match (status, purge) {
            (Some("trashed"), false) => anyhow::bail!(
                "Attachment {id} is already in the trash; pass --purge (MCP: `purge`) to delete it \
                 permanently"
            ),
            (Some("trashed"), true) => Ok(Self::Purge),
            (_, false) => Ok(Self::Trash),
            (_, true) => Ok(Self::TrashThenPurge),
        }
    }

    /// The query string of each `DELETE` the plan sends, in order.
    pub fn queries(self) -> &'static [Option<&'static str>] {
        match self {
            Self::Trash => &[None],
            Self::TrashThenPurge => &[None, Some("purge=true")],
            Self::Purge => &[Some("purge=true")],
            Self::Discard => &[Some("draft=true")],
        }
    }

    /// What a sent removal of `what`, such as `page 123`, is reported as,
    /// with `place` (such as ` on https://…`) naming where. It says whether
    /// the content went to the trash, and so can be restored
    /// (rust-works/jiraiya#508).
    pub(crate) fn done(self, what: &str, place: &str) -> String {
        match self {
            Self::Trash => format!("Moved {what} to the trash{place}"),
            Self::TrashThenPurge => {
                format!("Moved {what} to the trash{place}, then purged it (deleted permanently)")
            }
            Self::Purge => format!("Purged {what} from the trash{place} (deleted permanently)"),
            Self::Discard => format!("Discarded {what}{place}"),
        }
    }

    /// What happens to the content, completing "it would be ...".
    pub fn outcome(self) -> &'static str {
        match self {
            Self::Trash => "moved to the trash",
            Self::TrashThenPurge => "moved to the trash, then purged (deleted permanently)",
            Self::Purge => "purged from the trash (deleted permanently)",
            Self::Discard => "discarded (deleted permanently, not moved to the trash)",
        }
    }
}

/// Confluence Cloud REST API v2 backend.
///
/// Its [`AtlassianApi`] implementation reads and writes pages;
/// [`ConfluenceApi::content`] gives one for blog posts.
pub struct ConfluenceApi {
    client: AtlassianClient,
}

impl ConfluenceApi {
    /// Creates a new Confluence API backend.
    pub fn new(client: AtlassianClient) -> Self {
        Self { client }
    }

    /// Refuses a call with no Server/Data Center form under a personal access
    /// token, before it sends anything. See
    /// [`AtlassianClient::require_confluence_cloud`].
    fn require_cloud(&self, what: &'static str, gap: Gap) -> Result<()> {
        self.client.require_confluence_cloud(what, gap)
    }

    /// Refuses a command that reads or writes bodies under a personal access
    /// token, before it sends anything. Its body reads would be refused
    /// anyway, and a listing it starts with (versions, a space's pages) would
    /// be sent for nothing first.
    pub fn require_bodies(&self, what: &'static str) -> Result<()> {
        self.require_cloud(what, Gap::RichText)
    }

    /// The pages or the blog posts of the site, as an [`AtlassianApi`] that
    /// reads and writes their bodies.
    pub fn content(&self, content_type: ConfluenceContentType) -> ConfluenceContent<'_> {
        ConfluenceContent {
            api: self,
            content_type,
        }
    }
}

impl ConfluenceApi {
    /// `result`, with `hint`'s advice when it is a failed request of
    /// `content_type` content `id` and `id` is something else.
    ///
    /// Commands read a page unless told the ID is a blog post's (or read only
    /// one type), and Confluence answers a request for another type's ID as
    /// it would for missing content. So when a request fails with a 404 or
    /// 400, one more request asks for the other type with the ID. If there is
    /// such content, the error says what it is and gives the advice in the
    /// caller's spelling ([`BLOG_FLAG_CLI`], [`BLOG_FLAG_MCP`], [`READ_CLI`]
    /// and the like). If the answer does not say, the advice is given as a
    /// possibility. If there is none, a last request asks what kind of content
    /// the ID is, and a folder, whiteboard or the like is named in the same
    /// way; otherwise the error is returned as it was. A success and any other
    /// failure are returned unchanged with no request.
    pub async fn hint_content_type<T>(
        &self,
        result: Result<T>,
        content_type: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<T> {
        let error = match result {
            Err(error) if may_be_another_content_type(&error) => error,
            result => return result,
        };
        Err(match self.other_target(content_type, id, hint).await {
            OtherTarget::Is(why) | OtherTarget::MayBe(why) => error.context(why),
            OtherTarget::Unnamed => error,
        })
    }

    /// What to say, with `hint`'s advice, of an ID `id` that Confluence says
    /// is not `content_type` content but something else, or `None` when it
    /// does not say so. For a refusal made before the ID was read, whose
    /// advice would be wrong for such an ID: unlike
    /// [`Self::hint_content_type`], it offers no possibility.
    pub async fn other_target_named(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Option<String> {
        match self.other_target(content_type, id, hint).await {
            OtherTarget::Is(why) => Some(why),
            OtherTarget::MayBe(_) | OtherTarget::Unnamed => None,
        }
    }

    /// What ID `id` is, asked for as `content_type` content that it may not
    /// be, as [`Self::hint_content_type`] says it.
    async fn other_target(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> OtherTarget {
        let other = content_type.other();
        let advice = hint.advice(other);
        match self.is_content_of(other, id).await {
            Some(true) => OtherTarget::Is(format!(
                "{id} is a {}, not a {}: {advice}",
                other.noun(),
                content_type.noun()
            )),
            Some(false) => self
                .other_content_named(id, content_type.noun(), hint)
                .await
                .map_or(OtherTarget::Unnamed, OtherTarget::Is),
            None => OtherTarget::MayBe(format!("If {id} is a {}, {advice}", other.noun())),
        }
    }

    /// [`Self::hint_content_type`] for a request that takes a page's ID and a
    /// blog post's alike, such as an attachment listing: only content that is
    /// neither is named.
    pub async fn hint_page_or_blog_post<T>(
        &self,
        result: Result<T>,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<T> {
        match result {
            Err(error) if may_be_another_content_type(&error) => Err(self
                .name_other_content(error, id, "page or blog post", hint)
                .await),
            result => result,
        }
    }

    /// `error`, saying what `id` is and giving `hint`'s advice when it is
    /// neither a page nor a blog post, and unchanged otherwise. `wanted` is
    /// what the failed request was for.
    async fn name_other_content(
        &self,
        error: anyhow::Error,
        id: &str,
        wanted: &str,
        hint: ContentTypeHint,
    ) -> anyhow::Error {
        match self.other_content_named(id, wanted, hint).await {
            Some(why) => error.context(why),
            None => error,
        }
    }

    /// What to say of `id`, with `hint`'s advice, when it is neither a page
    /// nor a blog post. `wanted` is what was asked for.
    async fn other_content_named(
        &self,
        id: &str,
        wanted: &str,
        hint: ContentTypeHint,
    ) -> Option<String> {
        let kind = self.other_content(id).await?;
        Some(format!(
            "{id} is {}, not a {wanted}: {}",
            kind.described(),
            hint.advice_for(kind)
        ))
    }

    /// [`Self::hint_content_type`] with `hint`, or `result` unchanged without
    /// one. For the first read of a plan, whose later requests are of an ID
    /// already found to be `content_type` content.
    async fn hint_first_read<T>(
        &self,
        result: Result<T>,
        content_type: ConfluenceContentType,
        id: &str,
        hint: Option<ContentTypeHint>,
    ) -> Result<T> {
        match hint {
            Some(hint) => self.hint_content_type(result, content_type, id, hint).await,
            None => result,
        }
    }

    /// Whether `content_type` content has ID `id`, or `None` when Confluence's
    /// answer does not say. A 400 says the ID is no content's at all, as for
    /// one that is not a number.
    ///
    /// Under a personal access token it asks nothing and answers `Some(false)`:
    /// Server and Data Center have no v2 API to ask, and the v1 calls they
    /// serve take a page's ID and a blog post's alike.
    async fn is_content_of(&self, content_type: ConfluenceContentType, id: &str) -> Option<bool> {
        if self
            .require_cloud(
                "Asking whether an ID is a page's or a blog post's",
                Gap::V1Form,
            )
            .is_err()
        {
            return Some(false);
        }
        let url = self.content_v2_url(content_type, id).ok()?;
        let response = self.client.get_json(&url).await.ok()?;
        match response.status().as_u16() {
            200..=299 => Some(true),
            400 | 404 => Some(false),
            _ => None,
        }
    }

    /// What content `id` is, when it is neither a page nor a blog post. `None`
    /// when it is one of those, when there is no such content, and when
    /// Confluence's answer does not say.
    ///
    /// Under a personal access token it asks nothing, as Server and Data
    /// Center have no v2 API to ask.
    async fn other_content(&self, id: &str) -> Option<OtherContent> {
        self.require_cloud("Asking what kind of content an ID is", Gap::CloudOnly)
            .ok()?;
        let (content_type, _) = self.content_type_and_status(id, NAMING_READS).await.ok()?;
        OtherContent::from_type(content_type.as_deref()?)
    }
}

/// The pages or the blog posts of a Confluence site, read and written through
/// [`AtlassianApi`]. Made by [`ConfluenceApi::content`].
pub struct ConfluenceContent<'a> {
    api: &'a ConfluenceApi,
    content_type: ConfluenceContentType,
}

impl ConfluenceContent<'_> {
    /// The type of content this reads and writes.
    pub fn content_type(&self) -> ConfluenceContentType {
        self.content_type
    }

    /// [`ConfluenceApi::check_title_change`] for this type of content.
    pub async fn check_title_change(
        &self,
        id: &str,
        current: &ContentItem,
        title: Option<&str>,
    ) -> Result<()> {
        self.api
            .check_title_change(self.content_type, id, current, title)
            .await
    }
}

/// Refuses to restore a version of page or blog post `id` unless its `status`
/// is that of a published one.
fn require_restorable_version(
    content_type: ConfluenceContentType,
    id: &str,
    status: &str,
) -> Result<()> {
    let what = content_type.capitalized();
    match status {
        "current" => Ok(()),
        "trashed" => anyhow::bail!(
            "{what} {id} is trashed: restore it from the trash first, then restore the version"
        ),
        other => anyhow::bail!(
            "{what} {id} is {other}: only the versions of a published {content_type} can be \
             restored"
        ),
    }
}

/// The ADF of `body`, JSON in a string as Confluence sends it; `None` when it
/// sent none.
fn adf_text(body: Option<ConfluenceBody>) -> Option<String> {
    body.and_then(|body| body.atlas_doc_format)
        .map(|adf| adf.value)
}

impl AtlassianApi for ConfluenceContent<'_> {
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
        Box::pin(self.api.get_content_of(self.content_type, id))
    }

    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        title: Option<&'a str>,
        base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u32>>> + Send + 'a>> {
        Box::pin(
            self.api
                .update_content_of(self.content_type, id, body_adf, title, base_version),
        )
    }

    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        self.api.verify_auth()
    }

    fn backend_name(&self) -> &'static str {
        self.api.backend_name()
    }

    fn get_editor_draft<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<EditorDraft>>> + Send + 'a>> {
        Box::pin(self.api.editor_draft_of(self.content_type, id))
    }

    fn get_inline_comments<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ConfluenceComment>>> + Send + 'a>> {
        Box::pin(
            self.api
                .get_comments_of(self.content_type, id, CommentKind::Inline),
        )
    }
}

impl AtlassianApi for ConfluenceApi {
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
        Box::pin(self.get_content_of(ConfluenceContentType::Page, id))
    }

    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        title: Option<&'a str>,
        base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u32>>> + Send + 'a>> {
        Box::pin(self.update_content_of(
            ConfluenceContentType::Page,
            id,
            body_adf,
            title,
            base_version,
        ))
    }

    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        // Confluence's own current user: Jira's `myself` is another product,
        // and is refused under a personal access token.
        Box::pin(async move {
            let user = self.client.auth_identity(AuthService::Confluence).await?;
            Ok(user.display_name)
        })
    }

    fn backend_name(&self) -> &'static str {
        "confluence"
    }

    fn get_editor_draft<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<EditorDraft>>> + Send + 'a>> {
        Box::pin(self.editor_draft_of(ConfluenceContentType::Page, id))
    }

    fn get_inline_comments<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ConfluenceComment>>> + Send + 'a>> {
        Box::pin(self.get_page_inline_comments(id))
    }
}

impl ConfluenceApi {
    /// Fetches a page or blog post with its ADF body.
    async fn get_content_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<ContentItem> {
        self.require_cloud("Reading a Confluence page or blog post", Gap::RichText)?;
        let url = format!(
            "{}?body-format=atlas_doc_format",
            self.content_v2_url(content_type, id)?
        );

        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {content_type}"))?;

        let page: ConfluencePageResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            content_type.parse_failure(),
        )
        .await?;

        debug!(
            id = page.id,
            title = page.title,
            content_type = content_type.as_str(),
            "Fetched Confluence content"
        );

        // Confluence returns ADF as a JSON string — parse it to a Value.
        let body_adf = if let Some(body) = &page.body {
            if let Some(atlas_doc) = &body.atlas_doc_format {
                if tracing::enabled!(tracing::Level::TRACE) {
                    if let Ok(pretty) = serde_json::from_str::<serde_json::Value>(&atlas_doc.value)
                        .and_then(|v| serde_json::to_string_pretty(&v))
                    {
                        tracing::trace!("Original ADF from Confluence:\n{pretty}");
                    }
                }
                Some(
                    serde_json::from_str(&atlas_doc.value)
                        .context("Failed to parse ADF from Confluence body")?,
                )
            } else {
                None
            }
        } else {
            None
        };

        // Resolve space key from space ID.
        let space_key = self.resolve_space_key(&page.space_id).await?;
        let live_doc = page.is_live_doc();

        Ok(ContentItem {
            id: page.id,
            title: page.title,
            body_adf,
            metadata: ContentMetadata::Confluence {
                content_type,
                space_key,
                status: Some(page.status),
                version: page.version.map(|v| v.number),
                parent_id: page.parent_id,
                live_doc,
            },
        })
    }

    /// Replaces the body, and optionally the title, of a page or blog post.
    /// See [`AtlassianApi::update_content`].
    async fn update_content_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        body_adf: &ValidatedAdfDocument,
        title: Option<&str>,
        base_version: Option<u32>,
    ) -> Result<Option<u32>> {
        self.require_cloud("Writing a Confluence page or blog post", Gap::RichText)?;
        // Fetch the current content to get its status, version number and title.
        let current = self.get_content_of(content_type, id).await?;
        let (current_version, current_status) = match &current.metadata {
            ContentMetadata::Confluence {
                version, status, ..
            } => (version.unwrap_or(1), status.as_deref()),
            ContentMetadata::Jira { .. } => (1, None),
        };
        let status = PageStatus::of_content(content_type, id, current_status)?;

        if let Some(based_on) = base_version.filter(|v| *v != current_version) {
            return Err(AtlassianError::VersionConflict {
                content_type,
                page_id: id.to_string(),
                based_on,
                current: Some(current_version),
            }
            .into());
        }
        self.check_title_change(content_type, id, &current, title)
            .await?;
        let current_title = current.title;

        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;

        let version = status.next_version(current_version);
        debug!(
            id,
            content_type = content_type.as_str(),
            status = status.as_str(),
            version,
            adf_bytes = adf_json.len(),
            "Updating Confluence content"
        );
        if tracing::enabled!(tracing::Level::TRACE) {
            let pretty = serde_json::to_string_pretty(body_adf)
                .unwrap_or_else(|e| format!("<serialization error: {e}>"));
            tracing::trace!("ADF body for update:\n{pretty}");
        }

        let update = ConfluenceUpdateRequest {
            id: id.to_string(),
            status: status.as_str().to_string(),
            title: title.unwrap_or(&current_title).to_string(),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            },
            version: ConfluenceUpdateVersion {
                number: version,
                message: None,
            },
            owner_id: None,
        };

        let url = self.content_v2_url(content_type, id)?;

        let response = self
            .client
            .put_json(&url, &update)
            .await
            .with_context(|| format!("Failed to update Confluence {content_type}"))?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence update_content non-success");
            // The content moved on between the read above and this request.
            if is_version_conflict(status, &body) {
                return Err(AtlassianError::VersionConflict {
                    content_type,
                    page_id: id.to_string(),
                    based_on: current_version,
                    current: None,
                }
                .into());
            }
            return Err(confluence_write_error(status, body, body_adf));
        }

        // Confluence can accept an update without making a version of it, and
        // its answer names the version it holds (rust-works/jiraiya#596). An
        // answer that cannot be read does not undo the update.
        let held = response
            .json::<ConfluenceUpdateResponse>()
            .await
            .ok()
            .and_then(|answer| answer.version)
            .map(|held| held.number);
        Ok(held.filter(|&held| held == current_version && held != version))
    }
}

impl ConfluenceApi {
    /// `{instance}/wiki/api/v2/pages/{id}`, with the ID encoded as one path
    /// segment.
    fn page_url(&self, page_id: &str) -> Result<String> {
        self.content_v2_url(ConfluenceContentType::Page, page_id)
    }

    /// `{instance}/wiki/api/v2/{pages|blogposts}/{id}`, with the ID encoded as
    /// one path segment.
    fn content_v2_url(&self, content_type: ConfluenceContentType, id: &str) -> Result<String> {
        let what = match content_type {
            ConfluenceContentType::Page => "page ID",
            ConfluenceContentType::BlogPost => "blog post ID",
        };
        Ok(format!(
            "{}/wiki/api/v2/{}/{}",
            self.client.instance_url(),
            content_type.collection(),
            path_segment(what, id)?
        ))
    }

    /// `{instance}/wiki/rest/api/content/{id}` (the v1 content resource), or
    /// `{instance}/rest/api/content/{id}` on Server and Data Center, with the
    /// ID encoded as one path segment.
    fn content_url(&self, content_id: &str) -> Result<String> {
        Ok(self.client.confluence_rest_url(&format!(
            "content/{}",
            path_segment("content ID", content_id)?
        )))
    }

    /// The v2 URL of a footer or inline comment.
    fn comment_url(&self, comment_id: &str, kind: CommentKind) -> Result<String> {
        Ok(format!(
            "{}/wiki/api/v2/{}/{}",
            self.client.instance_url(),
            kind.endpoint_segment(),
            path_segment("comment ID", comment_id)?
        ))
    }

    /// The v2 URL of an attachment.
    fn attachment_url(&self, attachment_id: &str) -> Result<String> {
        Ok(format!(
            "{}/wiki/api/v2/attachments/{}",
            self.client.instance_url(),
            path_segment("attachment ID", attachment_id)?
        ))
    }

    /// Resolves a space key to a space ID via the Confluence API.
    pub async fn resolve_space_id(&self, space_key: &str) -> Result<String> {
        self.require_cloud("Looking up a Confluence space", Gap::V1Form)?;
        Ok(self.resolve_space(space_key).await?.id)
    }

    /// Finds the space with key `space_key`, which Confluence matches
    /// ignoring case.
    async fn resolve_space(&self, space_key: &str) -> Result<ConfluenceSpace> {
        // `list_spaces` drops a blank key, and an unfiltered list would
        // resolve to whichever space came first.
        if space_key.trim().is_empty() {
            anyhow::bail!("Space key must not be empty");
        }
        let page = self.list_spaces(&[space_key], None, None, None, 1).await?;

        page.results
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Space with key \"{space_key}\" not found"))
    }

    /// Reads one Confluence space in detail: the fields of
    /// [`list_spaces`](Self::list_spaces), its plain-text description, labels,
    /// creation date and author, and the operations the current user may
    /// perform there.
    ///
    /// `space` is read as a space ID when it is all digits, and as a key
    /// otherwise; an all-digit value no space has as its ID is then looked up
    /// as a key. `GET /wiki/api/v2/spaces/{id}` brings the labels and
    /// operations along; a list Confluence cut short there is read in full
    /// from `/spaces/{id}/labels` or `/spaces/{id}/operations`.
    pub async fn get_space(&self, space: &str) -> Result<ConfluenceSpaceDetails> {
        if self.client.is_confluence_server_dc() {
            return self.v1_get_space(space).await;
        }
        let space = space.trim();
        let numeric = !space.is_empty() && space.bytes().all(|b| b.is_ascii_digit());
        let found = if numeric {
            self.fetch_space_details(space).await?
        } else {
            None
        };
        let entry = if let Some(entry) = found {
            entry
        } else {
            let id = self.resolve_space_id(space).await?;
            self.fetch_space_details(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Space with key \"{space}\" not found"))?
        };
        let space_url = format!(
            "{}/wiki/api/v2/spaces/{}",
            self.client.instance_url(),
            path_segment("space ID", &entry.space.id)?
        );

        let labels = match entry.labels {
            Some(included) if !included.has_more() => included.results,
            _ => {
                self.drain_listing(format!("{space_url}/labels?limit=250"), "space labels")
                    .await?
            }
        };
        let operations = match entry.operations {
            Some(included) if !included.has_more() => included.results,
            _ => self.get_space_operations(&space_url).await?,
        };
        let operations = Some(operations);

        Ok(ConfluenceSpaceDetails {
            space: entry.space.into(),
            description: entry
                .description
                .and_then(|d| d.plain)
                .map(|p| p.value)
                .filter(|v| !v.is_empty()),
            created_at: entry.created_at,
            author_id: entry.author_id,
            labels: labels
                .into_iter()
                .map(|l| ConfluenceLabel {
                    id: l.id,
                    name: l.name,
                    prefix: l.prefix,
                })
                .collect(),
            operations,
        })
    }

    /// Reads the space with ID `id`, its description, labels and operations
    /// included; `None` when no space has that ID.
    async fn fetch_space_details(&self, id: &str) -> Result<Option<ConfluenceSpaceDetailsEntry>> {
        let url = format!(
            "{}/wiki/api/v2/spaces/{}?description-format=plain&include-labels=true&include-operations=true",
            self.client.instance_url(),
            path_segment("space ID", id)?
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence space")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let entry = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| format!("Failed to read Confluence space {id}"))?,
            "Failed to parse Confluence space response",
        )
        .await?;
        Ok(Some(entry))
    }

    /// Reads every operation the current user may perform in a space, from
    /// `{space_url}/operations`.
    async fn get_space_operations(&self, space_url: &str) -> Result<Vec<ConfluenceSpaceOperation>> {
        let response = self
            .client
            .get_json(&format!("{space_url}/operations"))
            .await
            .context("Failed to fetch Confluence space operations")?;
        let resp: ConfluenceSpaceOperationsResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response)
                .await
                .context("Failed to read Confluence space operations")?,
            "Failed to parse Confluence space operations response",
        )
        .await?;
        Ok(resp.operations)
    }

    /// Lists Confluence spaces (one page at a time).
    ///
    /// Optional filters: `keys` (matches any of the given space keys, each
    /// trimmed and the blank ones dropped; joined as a single comma-separated
    /// query parameter), `type` (one of `"global"`,
    /// `"personal"`, `"collaboration"`, `"knowledge_base"`), `status` (one of
    /// `"current"`, `"archived"`). One page of up to `limit` spaces is
    /// returned: pass [`ConfluenceSpacePage::next_cursor`] back as `cursor` to
    /// fetch the next one. A `limit` of 0 returns every space from `cursor` on.
    pub async fn list_spaces(
        &self,
        keys: &[&str],
        type_: Option<&str>,
        status: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceSpacePage> {
        if self.client.is_confluence_server_dc() {
            return self
                .v1_list_spaces(keys, type_, status, cursor, limit)
                .await;
        }
        let mut url = format!(
            "{}/wiki/api/v2/spaces?limit={}",
            self.client.instance_url(),
            page_limit(limit)
        );
        let keys = list_items(keys.iter().copied());
        if !keys.is_empty() {
            url.push_str("&keys=");
            url.push_str(&query_list(keys));
        }
        if let Some(t) = type_ {
            url.push_str("&type=");
            url.push_str(&query_value(t));
        }
        if let Some(s) = status {
            url.push_str("&status=");
            url.push_str(&query_value(s));
        }
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(&query_value(c));
        }

        if limit == 0 {
            let entries: Vec<ConfluenceSpaceEntry> =
                self.drain_listing(url, "Confluence spaces").await?;
            return Ok(ConfluenceSpacePage {
                results: entries.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to list Confluence spaces")?;

        let resp: ConfluenceSpacesResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence spaces response",
        )
        .await?;

        let next_cursor = resp
            .links
            .and_then(|l| l.next)
            .and_then(|next_path| extract_cursor_from_next(&next_path));

        let results = resp.results.into_iter().map(Into::into).collect();

        Ok(ConfluenceSpacePage {
            results,
            next_cursor,
        })
    }

    /// [`Self::list_space_pages`] for the space with key `space_key`.
    ///
    /// On Confluence Cloud it resolves the key to a space ID first. On Server
    /// and Data Center it lists by key, where only current pages are listed,
    /// in the server's order, and the cursor is the offset of the next
    /// response.
    pub async fn list_space_pages_by_key(
        &self,
        space_key: &str,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<PageSummaryPage> {
        if self.client.is_confluence_server_dc() {
            return self
                .v1_space_pages(space_key, status, sort, cursor, limit)
                .await;
        }
        let space_id = self.resolve_space_id(space_key).await?;
        self.list_space_pages(&space_id, status, sort, cursor, limit)
            .await
    }

    /// Enumerates pages within a Confluence space (one response at a time).
    ///
    /// Optional filters are passed through to the Confluence v2 API verbatim:
    /// `status` (`current`, `archived`, `trashed` or `deleted`) and `sort`
    /// (e.g. `id`, `-id`, `title`, `-title`, `created-date`, `-created-date`,
    /// `modified-date`, `-modified-date`). The `draft` status is refused here,
    /// as the API cannot list drafts. One response of up to `limit` pages is
    /// returned: pass [`PageSummaryPage::next_cursor`] back as `cursor` to
    /// fetch the next one. A `limit` of 0 returns every page from `cursor` on.
    pub async fn list_space_pages(
        &self,
        space_id: &str,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<PageSummaryPage> {
        self.require_cloud("Listing the pages of a Confluence space", Gap::V1Form)?;
        if status.is_some_and(|s| {
            s.split(',')
                .any(|one| one.trim().eq_ignore_ascii_case("draft"))
        }) {
            anyhow::bail!(
                "Confluence cannot list the drafts of a space: the page status must be current, \
                 archived, trashed or deleted"
            );
        }
        let mut url = format!(
            "{}/wiki/api/v2/spaces/{}/pages?limit={}",
            self.client.instance_url(),
            path_segment("space ID", space_id)?,
            page_limit(limit)
        );
        if let Some(s) = status {
            url.push_str("&status=");
            url.push_str(&query_value(s));
        }
        if let Some(s) = sort {
            url.push_str("&sort=");
            url.push_str(&query_value(s));
        }
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(&query_value(c));
        }

        if limit == 0 {
            let entries: Vec<ConfluenceSpacePageSummaryEntry> =
                self.drain_listing(url, "Confluence space pages").await?;
            return Ok(PageSummaryPage {
                results: entries.into_iter().map(PageSummary::from).collect(),
                next_cursor: None,
            });
        }

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to list Confluence space pages")?;

        let resp: ConfluenceSpacePagesSummaryResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence space pages response",
        )
        .await?;

        let next_cursor = resp
            .links
            .and_then(|l| l.next)
            .and_then(|next_path| extract_cursor_from_next(&next_path));

        let results = resp.results.into_iter().map(PageSummary::from).collect();

        Ok(PageSummaryPage {
            results,
            next_cursor,
        })
    }

    /// Creates a new Confluence page, published or as a draft.
    pub async fn create_page(
        &self,
        space_key: &str,
        title: &str,
        body_adf: &ValidatedAdfDocument,
        parent_id: Option<&str>,
        status: PageStatus,
    ) -> Result<String> {
        self.create_content(
            ConfluenceContentType::Page,
            space_key,
            title,
            body_adf,
            parent_id,
            status,
        )
        .await
    }

    /// Creates a new Confluence blog post, published or as a draft.
    pub async fn create_blog_post(
        &self,
        space_key: &str,
        title: &str,
        body_adf: &ValidatedAdfDocument,
        status: PageStatus,
    ) -> Result<String> {
        self.create_content(
            ConfluenceContentType::BlogPost,
            space_key,
            title,
            body_adf,
            None,
            status,
        )
        .await
    }

    /// Creates a page or blog post and returns its ID. A blog post has no
    /// parent, so `parent_id` must be `None` for one.
    ///
    /// A check the create could not make (see
    /// [`NewContentCheck::unchecked`]) is reported through
    /// [`warnings::report`] before the create is sent, so it is known when
    /// Confluence then refuses the create too.
    ///
    /// [`Self::create_content_with`] creates a private page, a page at the
    /// root level of its space, or a live doc.
    pub async fn create_content(
        &self,
        content_type: ConfluenceContentType,
        space_key: &str,
        title: &str,
        body_adf: &ValidatedAdfDocument,
        parent_id: Option<&str>,
        status: PageStatus,
    ) -> Result<String> {
        self.create_content_with(
            content_type,
            space_key,
            title,
            body_adf,
            parent_id,
            status,
            NewContentOptions::default(),
        )
        .await
    }

    /// [`Self::create_content`] for content created with `options`. Options
    /// the content cannot be created with are refused before any request (see
    /// [`NewContentOptions::check`]).
    // The arguments of `create_content`, which callers pass by position, and
    // the options.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_content_with(
        &self,
        content_type: ConfluenceContentType,
        space_key: &str,
        title: &str,
        body_adf: &ValidatedAdfDocument,
        parent_id: Option<&str>,
        status: PageStatus,
        options: NewContentOptions,
    ) -> Result<String> {
        self.require_cloud("Creating a Confluence page or blog post", Gap::RichText)?;
        options.check(content_type, parent_id, status)?;
        let check = self
            .check_new_content(content_type, space_key, title, parent_id, status)
            .await?;
        check.unchecked.into_iter().for_each(warnings::report);
        let space_id = check.space_id;

        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;

        let request = ConfluenceCreateRequest {
            space_id,
            title: title.to_string(),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            },
            parent_id: parent_id.map(String::from),
            status: status.as_str().to_string(),
            subtype: options.subtype(),
        };

        let url = format!(
            "{}/wiki/api/v2/{}{}",
            self.client.instance_url(),
            content_type.collection(),
            options.query()
        );

        let create = new_content_create(content_type, space_key, title, status);
        let response = self
            .client
            .post_json(&url, &request)
            .await
            .map_err(|error| {
                create.send_failed(
                    error.context(format!("Failed to create Confluence {content_type}")),
                )
            })?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence create non-success");
            return Err(create.answered(status, confluence_write_error(status, body, body_adf)));
        }

        let resp: ConfluenceCreateResponse = AtlassianClient::parse_created(
            response,
            "Failed to parse Confluence create response",
            &create,
        )
        .await?;

        Ok(resp.id)
    }

    /// Makes every check a create of a page or blog post makes before sending
    /// it: the title's length, the space, the title against the content of
    /// the space, and a page's parent. The create dry runs use it to reject
    /// the same input.
    ///
    /// A draft does not hold its title, so only published content is checked
    /// against the titles of the space: a page against the current and
    /// archived pages, and a blog post against the blog posts of the date it
    /// would be published on. When that date cannot be told, the blog post's
    /// title is not checked, and [`NewContentCheck::unchecked`] says why.
    pub async fn check_new_content(
        &self,
        content_type: ConfluenceContentType,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
        status: PageStatus,
    ) -> Result<NewContentCheck> {
        self.require_cloud("Creating a Confluence page or blog post", Gap::RichText)?;
        if content_type == ConfluenceContentType::BlogPost && parent_id.is_some() {
            anyhow::bail!("A blog post has no parent page: create it without a parent");
        }
        check_page_title(title)?;
        let space_id = self.resolve_space_id(space_key).await?;
        let mut unchecked = None;
        if status == PageStatus::Current {
            match content_type {
                ConfluenceContentType::Page => {
                    if let Some(holder) = self.title_holder(&space_id, title, None).await? {
                        return Err(title_taken(title, space_key, &holder));
                    }
                }
                ConfluenceContentType::BlogPost => {
                    match self.new_blog_post_date(blog_date::now()).await {
                        Ok(date) => {
                            if let Some(holder) =
                                self.blog_title_holder(&space_id, title, date, None).await?
                            {
                                return Err(blog_title_taken(title, space_key, date, &holder));
                            }
                        }
                        Err(reason) => {
                            debug!(%reason, "The blog post's title was not checked");
                            unchecked = Some(format!(
                                "the title was not checked against the blog posts of space \
                                 {space_key}: {reason}. Confluence refuses a title another blog \
                                 post of the same date holds"
                            ));
                        }
                    }
                }
            }
        }
        if let Some(parent_id) = parent_id {
            self.check_parent("page", parent_id, space_key, &space_id)
                .await?;
        }
        Ok(NewContentCheck {
            space_id,
            unchecked,
        })
    }

    /// The date a blog post published at `now` would carry, or why it cannot
    /// be told (see [`blog_date::publication_date`]). Confluence dates it in
    /// the site's time zone, whatever the user's own zone.
    async fn new_blog_post_date(&self, now: jiff::Timestamp) -> Result<jiff::civil::Date, String> {
        let site = self.site_time_zone().await.map_err(|err| {
            // `jiraiya login` does not ask for the scope this read needs, so
            // an OAuth login is refused it as a matter of course: the reason
            // is kept short, without the whole explanation of the refusal.
            let why = match err.downcast_ref::<AtlassianError>() {
                Some(AtlassianError::OAuthScopeMismatch(_)) => {
                    "Atlassian refused the OAuth login, which needs the \
                     `manage:confluence-configuration` scope for it: see docs/oauth.md"
                        .to_string()
                }
                _ => format!("{err:#}"),
            };
            format!("the site's time zone could not be read ({why})")
        })?;
        blog_date::publication_date(now, &site)
    }

    /// The site's default time zone, from its system information.
    async fn site_time_zone(&self) -> Result<jiff::tz::TimeZone> {
        let url = format!(
            "{}/wiki/rest/api/settings/systemInfo",
            self.client.instance_url()
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to read the Confluence system information")?;
        let info: ConfluenceSystemInfo = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse the Confluence system information",
        )
        .await?;
        let name = info
            .default_time_zone
            .filter(|name| !name.trim().is_empty())
            .context("Confluence named no default time zone")?;
        jiff::tz::TimeZone::get(name.trim())
            .with_context(|| format!("the time zone {name:?} is not known here"))
    }

    /// The current blog post of space `space_id`, other than `except`,
    /// published on `date`, that holds `title`.
    ///
    /// Confluence keeps one title a day to a space among its blog posts,
    /// comparing them without case and trailing space; drafts and trashed
    /// blog posts hold none. Its title filter ignores case but not space, so
    /// the title is trimmed first.
    async fn blog_title_holder(
        &self,
        space_id: &str,
        title: &str,
        date: jiff::civil::Date,
        except: Option<&str>,
    ) -> Result<Option<ConfluenceDatedBlogPost>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let url = format!(
            "{}/wiki/api/v2/spaces/{}/blogposts?title={}&status=current&limit=250",
            self.client.instance_url(),
            path_segment("space ID", space_id)?,
            query_value(title)
        );
        let posts: Vec<ConfluenceDatedBlogPost> = self
            .drain_listing(url, "Confluence blog posts with the title")
            .await?;
        Ok(posts
            .into_iter()
            .find(|post| Some(post.id.as_str()) != except && post.date() == Some(date)))
    }

    /// The publication date of blog post `id`, from its web link, or `None`
    /// when the link carries none.
    async fn blog_post_date(&self, id: &str) -> Result<Option<jiff::civil::Date>> {
        let url = self.content_v2_url(ConfluenceContentType::BlogPost, id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence blog post")?;
        let post: ConfluenceDatedBlogPost = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence blog post response",
        )
        .await?;
        Ok(post.date())
    }

    /// Fails when writing `title` to `page_id`, as `current` stands, would be
    /// refused for the title: one that is too long, or one another page of
    /// the space holds, or for a blog post, another blog post of the space
    /// published the same date. Reads the site only when published content's
    /// title changes. A renamed blog post keeps its date, which its web link
    /// gives (see [`Self::check_new_content`]).
    pub async fn check_title_change(
        &self,
        content_type: ConfluenceContentType,
        page_id: &str,
        current: &ContentItem,
        title: Option<&str>,
    ) -> Result<()> {
        self.require_cloud("Renaming a Confluence page or blog post", Gap::V1Form)?;
        let Some(title) = title.filter(|title| *title != current.title) else {
            return Ok(());
        };
        check_page_title(title)?;
        let ContentMetadata::Confluence {
            space_key, status, ..
        } = &current.metadata
        else {
            return Ok(());
        };
        // A draft may take a title that other content holds.
        if status.as_deref().and_then(PageStatus::parse) == Some(PageStatus::Draft) {
            return Ok(());
        }
        let space_id = self.resolve_space_id(space_key).await?;
        match content_type {
            ConfluenceContentType::Page => {
                match self.title_holder(&space_id, title, Some(page_id)).await? {
                    Some(holder) => Err(title_taken(title, space_key, &holder)),
                    None => Ok(()),
                }
            }
            ConfluenceContentType::BlogPost => {
                let Some(date) = self.blog_post_date(page_id).await? else {
                    debug!(page_id, "No date in the blog post's link: title unchecked");
                    return Ok(());
                };
                match self
                    .blog_title_holder(&space_id, title, date, Some(page_id))
                    .await?
                {
                    Some(holder) => Err(blog_title_taken(title, space_key, date, &holder)),
                    None => Ok(()),
                }
            }
        }
    }

    /// Fails when the title of page `id`, in space `space_id`, is held by
    /// another current or archived page, so that making it current would be
    /// refused. `refusal` begins the error, e.g. "Page 1 was not published".
    async fn check_title_free(
        &self,
        id: &str,
        space_id: &str,
        title: &str,
        refusal: &str,
        remedy: &str,
    ) -> Result<()> {
        let Some(holder) = self.title_holder(space_id, title, Some(id)).await? else {
            return Ok(());
        };
        let space_key = self.space_key_for_message(space_id).await;
        anyhow::bail!(
            "{refusal}: its title {title:?} {}. {remedy}",
            held_by(&space_key, &holder)
        )
    }

    /// [`Self::check_title_free`] for a page or blog post: fails when
    /// `title`, which content `id` of space `space_id` would take on becoming
    /// current, is held by other content in `scope`. `refusal` begins the
    /// error, and `remedy` ends it.
    ///
    /// Returns why the title was not checked, when it is a blog post's whose
    /// date could not be told.
    async fn check_title_free_in(
        &self,
        scope: TitleScope,
        id: &str,
        space_id: &str,
        title: &str,
        refusal: &str,
        remedy: &str,
    ) -> Result<Option<String>> {
        let date = match scope {
            TitleScope::Pages => {
                self.check_title_free(id, space_id, title, refusal, remedy)
                    .await?;
                return Ok(None);
            }
            TitleScope::BlogPosts(Ok(date)) => date,
            TitleScope::BlogPosts(Err(reason)) => {
                debug!(%reason, "The blog post's title was not checked");
                let space_key = self.space_key_for_message(space_id).await;
                return Ok(Some(format!(
                    "the title was not checked against the blog posts of space {space_key}: \
                     {reason}. A space holds one blog post per title a day"
                )));
            }
        };
        let Some(holder) = self
            .blog_title_holder(space_id, title, date, Some(id))
            .await?
        else {
            return Ok(None);
        };
        let space_key = self.space_key_for_message(space_id).await;
        anyhow::bail!(
            "{refusal}: its title {title:?} {}. {remedy}",
            blog_held_by(&space_key, date, &holder)
        )
    }

    /// The key of space `space_id` for a message, or `with ID {space_id}`
    /// when it cannot be read: the key only words a message, so a failed
    /// lookup must not hide it.
    async fn space_key_for_message(&self, space_id: &str) -> String {
        self.resolve_space_key(space_id)
            .await
            .inspect_err(|err| debug!(error = %err, "The space key is not known"))
            .unwrap_or_else(|_| format!("with ID {space_id}"))
    }

    /// The page of space `space_id`, other than `except`, that holds `title`.
    ///
    /// Confluence keeps one title to a space among its current and archived
    /// pages, comparing them without case and trailing space; drafts and
    /// trashed pages hold none. Its title filter ignores case but not space,
    /// so the title is trimmed first.
    async fn title_holder(
        &self,
        space_id: &str,
        title: &str,
        except: Option<&str>,
    ) -> Result<Option<PageSummary>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let url = format!(
            "{}/wiki/api/v2/spaces/{}/pages?title={}&status=current,archived",
            self.client.instance_url(),
            path_segment("space ID", space_id)?,
            query_value(title)
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to look up the title in the Confluence space")?;
        let pages: ConfluenceSpacePagesSummaryResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence space pages response",
        )
        .await?;
        Ok(pages
            .results
            .into_iter()
            .map(PageSummary::from)
            .find(|page| Some(page.id.as_str()) != except))
    }

    /// Fails when a page or folder (`what`) could not be created under
    /// `parent_id` in space `space_key` (ID `space_id`): the parent is missing,
    /// trashed or archived, in another space, or of a kind that has no
    /// children (a blog post, comment or attachment). It is read as
    /// [`Self::read_v2_content`] reads content, and else with the v1 content
    /// resource, which serves every kind.
    async fn check_parent(
        &self,
        what: &str,
        parent_id: &str,
        space_key: &str,
        space_id: &str,
    ) -> Result<()> {
        let parent = match self.read_v2_parent(parent_id, space_key, space_id).await {
            Some(parent) => parent,
            None => self.read_v1_parent(parent_id).await?,
        };

        // Only what Confluence is known to refuse is refused here; anything
        // else is left to the create.
        let parent_kind = parent.content_type.as_deref().unwrap_or_default().trim();
        if let Some(kind) = childless_kind(parent_kind) {
            anyhow::bail!(
                "Parent {parent_id} is {kind}, which cannot have a {what} under it. Name another \
                 parent, or create the {what} without one"
            );
        }
        let parent_status = parent.status.as_deref().unwrap_or_default().trim();
        if ["trashed", "archived", "deleted"]
            .iter()
            .any(|refused| parent_status.eq_ignore_ascii_case(refused))
        {
            anyhow::bail!(
                "Parent {parent_id} is {parent_status}: a {what} can be created only under a \
                 current or draft page or folder"
            );
        }
        let Some(space) = parent.space else {
            return Ok(());
        };
        let same_space = match space.id() {
            Some(id) => id == space_id,
            None => space.key.eq_ignore_ascii_case(space_key),
        };
        if !same_space {
            anyhow::bail!(
                "Parent {parent_id} is in space {}, not {space_key}: a {what} is created in its \
                 parent's space. Name a parent in {space_key}, or create the {what} in {}",
                space.key,
                space.key
            );
        }
        Ok(())
    }

    /// The parent of new content from the v2 reads, for a create in space
    /// `space_key` (ID `space_id`). `None` leaves the answer to
    /// [`Self::read_v1_parent`]: when [`Self::read_v2_content`] has none, and
    /// when the key of another space the parent is in cannot be read.
    async fn read_v2_parent(
        &self,
        parent_id: &str,
        space_key: &str,
        space_id: &str,
    ) -> Option<ConfluenceParentResponse> {
        let (content_type, state) = self.read_v2_content(parent_id, TREE_READS).await?;
        // The key only names another space in the refusal.
        let key = if state.space_id == space_id {
            space_key.to_string()
        } else {
            self.resolve_space_key(&state.space_id).await.ok()?
        };
        Some(ConfluenceParentResponse {
            content_type: Some(content_type.to_string()),
            status: Some(state.status),
            space: Some(ConfluenceParentSpace {
                id: Some(serde_json::Value::String(state.space_id)),
                key,
            }),
        })
    }

    /// The parent of new content from the v1 content resource.
    async fn read_v1_parent(&self, parent_id: &str) -> Result<ConfluenceParentResponse> {
        // Without a status, v1 finds neither drafts, which can be parents, nor
        // trashed pages, which are worth naming.
        let url = format!("{}?expand=space&status=any", self.content_url(parent_id)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the parent")?;
        let status = response.status().as_u16();
        if matches!(status, 403 | 404) {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "Parent {parent_id} not found, or you may not view it (HTTP {status}). \
                 Confluence response: {}",
                summarize_body(&body)
            );
        }
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence parent response",
        )
        .await
    }

    /// Fetches a blog post with its ADF body.
    pub async fn get_blog_post(&self, id: &str) -> Result<ContentItem> {
        self.get_content_of(ConfluenceContentType::BlogPost, id)
            .await
    }

    /// [`Self::list_blog_posts`] in the space with key `space_key`, or across
    /// the site.
    ///
    /// On Confluence Cloud it resolves the key to a space ID first, and reads
    /// the posts' spaces afterwards for [`BlogPostSummary::space_key`], which
    /// stays empty when they cannot be read. On Server and Data Center it
    /// lists by key, the server's order, with no sort, and the cursor is the
    /// offset of the next response.
    pub async fn list_blog_posts_by_key(
        &self,
        space_key: Option<&str>,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<BlogPostSummaryPage> {
        if self.client.is_confluence_server_dc() {
            return self
                .v1_blog_posts(space_key, status, sort, cursor, limit)
                .await;
        }
        let space_id = match space_key {
            Some(key) => Some(self.resolve_space_id(key).await?),
            None => None,
        };
        let mut page = self
            .list_blog_posts(space_id.as_deref(), status, sort, cursor, limit)
            .await?;
        self.name_blog_post_spaces(&mut page.results).await;
        Ok(page)
    }

    /// Fills in each blog post's space key from its space ID, on Cloud, whose
    /// blog post listing gives the ID alone. The listing is already read, so a
    /// failure here only leaves keys out.
    async fn name_blog_post_spaces(&self, posts: &mut [BlogPostSummary]) {
        let ids: BTreeSet<&str> = posts
            .iter()
            .filter_map(|post| post.space_id.as_deref())
            .collect();
        let ids: Vec<&str> = ids.into_iter().collect();
        let mut keys = HashMap::new();
        for some in ids.chunks(MAX_PAGE_LIMIT as usize) {
            let url = format!(
                "{}/wiki/api/v2/spaces?limit={}&ids={}",
                self.client.instance_url(),
                some.len(),
                query_list(some.iter().copied())
            );
            match self
                .drain_listing::<ConfluenceSpaceEntry>(url, "Confluence spaces")
                .await
            {
                Ok(spaces) => keys.extend(
                    spaces
                        .into_iter()
                        .filter_map(|space| Some((space.id, space.key?))),
                ),
                Err(err) => debug!("Could not read the spaces of the blog posts: {err:#}"),
            }
        }
        for post in posts {
            post.space_key = post
                .space_id
                .as_deref()
                .and_then(|id| keys.get(id))
                .cloned();
        }
    }

    /// Lists blog posts, in one space or across the site (one response at a
    /// time).
    ///
    /// `status` (`current`, `trashed` or `deleted`, comma-separated) and `sort`
    /// (e.g. `id`, `-id`, `title`, `created-date`, `-created-date`,
    /// `modified-date`) are passed through to the v2 API. The `draft` status is
    /// refused here, as the API cannot list drafts. Pass
    /// [`BlogPostSummaryPage::next_cursor`] back as `cursor` to fetch the next
    /// response. A `limit` of 0 returns every blog post from `cursor` on.
    pub async fn list_blog_posts(
        &self,
        space_id: Option<&str>,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<BlogPostSummaryPage> {
        self.require_cloud("Listing Confluence blog posts", Gap::V1Form)?;
        if status.is_some_and(|s| {
            s.split(',')
                .any(|one| one.trim().eq_ignore_ascii_case("draft"))
        }) {
            anyhow::bail!(
                "Confluence cannot list draft blog posts: the status must be current, trashed or \
                 deleted"
            );
        }
        let mut url = match space_id {
            Some(space_id) => format!(
                "{}/wiki/api/v2/spaces/{}/blogposts?limit={}",
                self.client.instance_url(),
                path_segment("space ID", space_id)?,
                page_limit(limit)
            ),
            None => format!(
                "{}/wiki/api/v2/blogposts?limit={}",
                self.client.instance_url(),
                page_limit(limit)
            ),
        };
        if let Some(s) = status {
            url.push_str("&status=");
            url.push_str(&query_value(s));
        }
        if let Some(s) = sort {
            url.push_str("&sort=");
            url.push_str(&query_value(s));
        }
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(&query_value(c));
        }

        if limit == 0 {
            let entries: Vec<ConfluenceBlogPostEntry> =
                self.drain_listing(url, "Confluence blog posts").await?;
            return Ok(BlogPostSummaryPage {
                results: entries.into_iter().map(BlogPostSummary::from).collect(),
                next_cursor: None,
            });
        }

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to list Confluence blog posts")?;

        let resp: ConfluenceListing<ConfluenceBlogPostEntry> = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence blog posts response",
        )
        .await?;

        let next_cursor = resp
            .links
            .and_then(|l| l.next)
            .and_then(|next_path| extract_cursor_from_next(&next_path));

        Ok(BlogPostSummaryPage {
            results: resp
                .results
                .into_iter()
                .map(BlogPostSummary::from)
                .collect(),
            next_cursor,
        })
    }

    /// Moves or reparents a Confluence page or folder, into the target's space.
    ///
    /// Uses the v1 move endpoint (`PUT /wiki/rest/api/content/{id}/move/{position}/{target}`),
    /// which moves folders and other content as it does pages, takes everything
    /// under what moves along, and puts it in the target's space whatever the
    /// position.
    ///
    /// What moves and the target are read first. A move Confluence is known to
    /// refuse, of or relative to a blog post or content in the trash, is not
    /// sent. A move into another space changes permissions, URLs and search
    /// scope, so unless `cross_space` is [`CrossSpaceMove::Allow`] both reads
    /// must succeed and a target in another space is refused.
    ///
    /// After the move, what moved is read back through the endpoint serving its
    /// type, with its ancestors and space, to populate the returned
    /// [`MovedPage`]. An OAuth login refused that endpoint for lack of its
    /// scope still gets the title and parent from the other reads. Once the
    /// move has succeeded this does not fail: what cannot be read is named in
    /// [`MovedPage::warning`].
    pub async fn move_page(
        &self,
        page_id: &str,
        target_id: &str,
        position: MovePosition,
        cross_space: CrossSpaceMove,
    ) -> Result<MovedPage> {
        self.require_cloud("Moving a Confluence page or folder", Gap::CloudOnly)?;
        let url = format!(
            "{}/move/{}/{}",
            self.content_url(page_id)?,
            position.as_str(),
            path_segment("target page ID", target_id)?
        );

        let MoveSource {
            content_type,
            space_key: from_space,
        } = self.check_move(page_id, target_id, cross_space).await?;

        let response = self
            .client
            .put_json(&url, &serde_json::json!({}))
            .await
            .context("Failed to send Confluence move request")?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            let noun = move_noun(content_type.as_deref());
            if status == 403 {
                anyhow::bail!(
                    "Move failed: insufficient permissions to move {noun} {page_id} \
                     relative to target {target_id}. Confluence response: {}",
                    summarize_body(&body)
                );
            }
            if status == 404 {
                anyhow::bail!(
                    "Move failed: {noun} {page_id} or target {target_id} not found, \
                     or insufficient permissions. Confluence response: {}",
                    summarize_body(&body)
                );
            }
            if status == 400 {
                if let Some(reason) = move_refusal_reason(&body) {
                    let relation = match position {
                        MovePosition::Append => "under",
                        MovePosition::Before => "before",
                        MovePosition::After => "after",
                    };
                    anyhow::bail!(
                        "Move failed: Confluence refused to move {noun} {page_id} {relation} \
                         target {target_id}: {} Nothing was moved.",
                        summarize_body(&reason)
                    );
                }
            }
            return Err(AtlassianError::ApiRequestFailed { status, body }.into());
        }

        // It has moved, so a failure to read it back is not a failure of the
        // move. Its type says which endpoint serves it.
        let after = self.read_content_space(page_id).await;
        let content_type = after
            .as_ref()
            .ok()
            .and_then(|content| content.content_type.clone())
            .or(content_type);
        let read_title = after
            .as_ref()
            .ok()
            .and_then(|content| content.title.clone());
        let space_key = after.and_then(|content| content.space_key());
        let (item, ancestors) = match container_collection(content_type.as_deref()) {
            Some(collection) => {
                let item = self.fetch_moved_container(collection, page_id).await;
                let ancestors: Result<Vec<String>> = self
                    .get_container_ancestors(collection, page_id)
                    .await
                    .map(|ancestors| ancestors.into_iter().map(|a| a.id).collect());
                (
                    recover_moved_item(item, read_title, ancestors.as_ref().ok()),
                    ancestors,
                )
            }
            None => (
                self.fetch_moved_page(page_id)
                    .await
                    .map(|page| (page.title, page.parent_id)),
                self.get_ancestor_ids(page_id).await,
            ),
        };
        let unread: Vec<String> = [
            item.as_ref().err(),
            ancestors.as_ref().err(),
            space_key.as_ref().err(),
        ]
        .into_iter()
        .flatten()
        .map(|error| format!("{error:#}"))
        .collect();
        let moved = capitalised(move_noun(content_type.as_deref()));
        let mut warnings = Vec::new();
        if let Err(error) = &from_space {
            warnings.push(format!(
                "{moved} {page_id} was moved, but the space it was in could not be read \
                 beforehand: {error:#}"
            ));
        }
        if !unread.is_empty() {
            warnings.push(format!(
                "{moved} {page_id} was moved, but its new position could not be read back: {}",
                unread.join("; ")
            ));
        }
        let warning = (!warnings.is_empty()).then(|| warnings.join(" "));
        let (title, parent_id) = match item {
            Ok((title, parent_id)) => (Some(title), parent_id),
            Err(_) => (None, None),
        };
        let space_key = space_key.ok();
        let previous_space_key = match (from_space, &space_key) {
            (Ok(from_space), Some(space_key)) if from_space != *space_key => Some(from_space),
            _ => None,
        };
        Ok(MovedPage {
            id: page_id.to_string(),
            title,
            space_key,
            previous_space_key,
            parent_id,
            ancestors: ancestors.ok(),
            warning,
        })
    }

    /// Reads what a move names, before moving it, and refuses what must not be
    /// sent: see [`Self::move_page`].
    async fn check_move(
        &self,
        page_id: &str,
        target_id: &str,
        cross_space: CrossSpaceMove,
    ) -> Result<MoveSource> {
        match cross_space {
            // Refused, the move needs both spaces, and fails without them.
            CrossSpaceMove::Refuse(hint) => {
                let (content_type, from_space) =
                    self.read_before_move(page_id, MoveRole::Source).await?;
                let (_, to_space) = self.read_before_move(target_id, MoveRole::Target).await?;
                if from_space != to_space {
                    let noun = move_noun(content_type.as_deref());
                    let hint = hint
                        .map(|hint| format!(" To move it, {hint}."))
                        .unwrap_or_default();
                    anyhow::bail!(
                        "Refusing to move {noun} {page_id} from space {from_space} to space \
                         {to_space}, the space of target {target_id}: that changes the \
                         permissions, URL and search scope of the {noun} and of everything \
                         under it. Nothing was moved.{hint}"
                    );
                }
                Ok(MoveSource {
                    content_type,
                    space_key: Ok(from_space),
                })
            }
            // Allowed, the move needs only the space it leaves, to report the
            // change, and goes ahead without it. The reads still refuse what
            // Confluence would.
            CrossSpaceMove::Allow => {
                let source = self.read_content_space(page_id).await;
                if let Ok(source) = &source {
                    ensure_movable(source, MoveRole::Source, page_id)?;
                }
                // The target is read only for this check, so a failure to
                // read it leaves the answer to the move itself.
                match self.read_content_space(target_id).await {
                    Ok(target) => ensure_movable(&target, MoveRole::Target, target_id)?,
                    Err(error) => debug!(%error, "The target of the move was not checked"),
                }
                Ok(match source {
                    Ok(source) => MoveSource {
                        space_key: source.space_key(),
                        content_type: source.content_type,
                    },
                    Err(error) => MoveSource {
                        content_type: None,
                        space_key: Err(error),
                    },
                })
            }
        }
    }

    /// Reads what moves, or its target, before a move that needs its space,
    /// and returns its type and space key. A failure means nothing was moved.
    async fn read_before_move(&self, id: &str, role: MoveRole) -> Result<(Option<String>, String)> {
        let name = match role {
            MoveRole::Source => "page or folder",
            MoveRole::Target => "target",
        };
        let unread = || format!("Failed to read the space of {name} {id}; nothing was moved");
        let content = self.read_content_space(id).await.map_err(|error| {
            match error.downcast_ref::<AtlassianError>() {
                Some(AtlassianError::ApiRequestFailed {
                    status: status @ (403 | 404),
                    body,
                }) => anyhow::anyhow!(
                    "Move failed: {name} {id} not found, or insufficient permissions to \
                     view it (HTTP {status}). Nothing was moved. Confluence response: {}",
                    summarize_body(body)
                ),
                _ => error.context(unread()),
            }
        })?;
        ensure_movable(&content, role, id)?;
        let space_key = content.space_key().with_context(unread)?;
        Ok((content.content_type, space_key))
    }

    /// The type, status and space ID of content `content_id`, from the v2
    /// read of its type, asking each of `reads` in turn until one has it.
    /// Atlassian publishes those reads, and not the v1 content resource
    /// (rust-works/jiraiya#759).
    ///
    /// `None` leaves the answer to [`Self::read_v1_content`]: for an ID that
    /// is not a number, which v2 does not take, for content of no type asked
    /// for, and whenever v2 does not answer with the content. Confluence
    /// Cloud only.
    async fn read_v2_content(
        &self,
        content_id: &str,
        reads: V2Reads,
    ) -> Option<(&'static str, ConfluenceV2ContentState)> {
        if content_id.is_empty() || !content_id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        for &(content_type, collection) in reads {
            let url = self.container_url(collection, content_id).ok()?;
            let response = match self.client.get_json(&url).await {
                Ok(response) => response,
                Err(error) => {
                    debug!(%error, collection, "The v2 read of the content failed");
                    return None;
                }
            };
            match response.status().as_u16() {
                200..=299 => {
                    return match response.json().await {
                        Ok(state) => Some((content_type, state)),
                        Err(error) => {
                            debug!(%error, collection, "The v2 content could not be parsed");
                            None
                        }
                    };
                }
                // No content of this type has the ID.
                404 => {}
                status => {
                    debug!(status, collection, "The v2 read of the content was refused");
                    return None;
                }
            }
        }
        None
    }

    /// The type and status of content `content_id`, whatever it is, on
    /// Confluence Cloud, asking the v2 `reads` first.
    async fn content_type_and_status(
        &self,
        content_id: &str,
        reads: V2Reads,
    ) -> Result<(Option<String>, Option<String>)> {
        if let Some((content_type, state)) = self.read_v2_content(content_id, reads).await {
            return Ok((Some(content_type.to_string()), Some(state.status)));
        }
        let content = self.read_v1_content(content_id).await?;
        Ok((content.content_type, content.status))
    }

    /// The type, status, space and title of a page, folder or other content
    /// item, whatever it is, on Confluence Cloud, as for the two a move names.
    /// The v2 reads are used where they give the type, status and space.
    async fn read_content_space(&self, content_id: &str) -> Result<ConfluenceContentSpaceResponse> {
        if let Some((content_type, state)) = self.read_v2_content(content_id, TREE_READS).await {
            match self.resolve_space_key(&state.space_id).await {
                Ok(key) => {
                    return Ok(ConfluenceContentSpaceResponse {
                        content_type: Some(content_type.to_string()),
                        title: state.title,
                        status: Some(state.status),
                        space: Some(ConfluenceContentSpace { key }),
                    })
                }
                Err(error) => debug!(%error, "The space of the v2 content could not be read"),
            }
        }
        self.read_v1_content(content_id).await
    }

    /// Reads the type, status and space of a page, folder or other content
    /// item with the v1 content resource, which serves every kind without
    /// being told which. On Confluence Cloud, where Atlassian does not publish
    /// it, it is asked only for what [`Self::read_v2_content`] does not answer
    /// (see "Endpoints Atlassian does not publish" in the user guide).
    async fn read_v1_content(&self, content_id: &str) -> Result<ConfluenceContentSpaceResponse> {
        // Without a status, v1 finds only current and archived content: a
        // draft can be moved too, and trashed content is worth naming.
        let url = format!("{}?expand=space&status=any", self.content_url(content_id)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence content")?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence content response",
        )
        .await
    }

    /// Copies a single Confluence page under a parent page or folder, or to
    /// the top of a space.
    ///
    /// Uses the v1 copy endpoint (`POST /wiki/rest/api/content/{id}/copy`),
    /// carrying what `options` names. Returns the new page's id and the title
    /// it got: Confluence appends a number to one that is taken. A blank title
    /// is refused, as Confluence would make one up. For a page with its
    /// descendants, see [`Self::copy_page_hierarchy`].
    pub async fn copy_page(
        &self,
        page_id: &str,
        destination: &CopyDestination,
        new_title: &str,
        options: CopyOptions,
    ) -> Result<CopiedPage> {
        self.require_cloud("Copying a Confluence page", Gap::CloudOnly)?;
        let url = format!("{}/copy", self.content_url(page_id)?);
        if new_title.trim().is_empty() {
            anyhow::bail!("Invalid title {new_title:?}: it must not be empty. Nothing was copied.");
        }
        check_page_title(new_title).context("Nothing was copied")?;
        match destination {
            CopyDestination::ParentPage(id) => {
                path_segment("destination page ID", id).context("Nothing was copied")?;
            }
            CopyDestination::Space(key) if key.trim().is_empty() => {
                anyhow::bail!("The destination space key must not be blank. Nothing was copied.");
            }
            CopyDestination::Space(_) => {}
        }

        let mut body = serde_json::Map::new();
        body.insert("destination".to_string(), destination.to_json());
        body.insert("pageTitle".to_string(), new_title.into());
        options.add_to(&mut body);

        let check = match destination {
            CopyDestination::ParentPage(id) => {
                format!("with `confluence children {id}` (MCP: `confluence_children`)")
            }
            CopyDestination::Space(key) => format!(
                "with `confluence space pages {key} --sort=-created-date` (MCP: \
                 `confluence_space_pages` with `sort: -created-date`)"
            ),
        };
        let create = Create::new(
            format!("The copy {new_title:?} of page {page_id} may have been made"),
            check,
        );
        let response = self
            .client
            .post_json(&url, &serde_json::Value::Object(body))
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to send Confluence copy request"))
            })?;

        let created: ConfluenceCreateResponse = AtlassianClient::parse_created(
            AtlassianClient::ensure_created(response, &create).await?,
            "Failed to parse Confluence copy response",
            &create,
        )
        .await?;

        Ok(CopiedPage {
            id: created.id,
            title: created.title,
        })
    }

    /// Starts copying a page and all its descendants under a destination
    /// parent page or folder, returning the ID of the long-running task that does it.
    ///
    /// Uses `POST /wiki/rest/api/content/{id}/pagehierarchy/copy`. Confluence
    /// refuses a copy into the source's own space that `titles` does not
    /// rename, since titles must be unique within a space; that refusal, like
    /// a missing destination, comes back at once rather than from the task.
    /// Follow the task with [`Self::get_long_task`] or
    /// [`Self::wait_for_long_task`].
    pub async fn copy_page_hierarchy(
        &self,
        page_id: &str,
        dest_parent_id: &str,
        options: CopyOptions,
        titles: &TitleOptions,
    ) -> Result<String> {
        self.require_cloud("Copying a Confluence page tree", Gap::CloudOnly)?;
        let url = format!("{}/pagehierarchy/copy", self.content_url(page_id)?);
        path_segment("destination page ID", dest_parent_id)?;
        if titles
            .prefix
            .as_deref()
            .is_some_and(|prefix| prefix.trim().is_empty())
        {
            anyhow::bail!("The title prefix must not be blank. Nothing was copied.");
        }
        if titles
            .replace
            .as_ref()
            .is_some_and(|(from, _)| from.is_empty())
        {
            anyhow::bail!("The text to replace in titles must not be empty. Nothing was copied.");
        }

        let mut body = serde_json::Map::new();
        body.insert("destinationPageId".to_string(), dest_parent_id.into());
        options.add_to(&mut body);
        if let Some(title_options) = titles.to_json() {
            body.insert("titleOptions".to_string(), title_options);
        }

        let create = Create::new(
            format!("The copy of page {page_id} and its descendants may have been started"),
            format!(
                "what is under {dest_parent_id} with `confluence children {dest_parent_id} \
                 --recursive` (MCP: `confluence_children` with `recursive: true`); Confluence \
                 copies in the background, so it may still be adding pages"
            ),
        );
        let response = self
            .client
            .post_json(&url, &serde_json::Value::Object(body))
            .await
            .map_err(|error| {
                create.send_failed(
                    error.context("Failed to send Confluence page hierarchy copy request"),
                )
            })?;
        let task: ConfluenceLongTaskRef = AtlassianClient::parse_created(
            AtlassianClient::ensure_created(response, &create).await?,
            "Failed to parse Confluence page hierarchy copy response",
            &create,
        )
        .await?;
        Ok(task.id)
    }

    /// Reads a long-running task (`GET /wiki/rest/api/longtask/{id}`), such as
    /// the one a page hierarchy copy starts.
    pub async fn get_long_task(&self, task_id: &str) -> Result<ConfluenceLongTask> {
        self.require_cloud("Reading a Confluence long-running task", Gap::ResponseShape)?;
        let url = format!(
            "{}/wiki/rest/api/longtask/{}",
            self.client.instance_url(),
            path_segment("task ID", task_id)?
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence long-running task")?;
        let raw: ConfluenceLongTaskRaw = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence long-running task",
        )
        .await?;
        Ok(raw.into())
    }

    /// Polls a long-running task every `interval` until it finishes, and
    /// returns it, successful or not.
    ///
    /// # Errors
    ///
    /// When a read fails, or the task has not finished after `timeout`. The
    /// error names the task, which may still be running.
    pub async fn wait_for_long_task(
        &self,
        task_id: &str,
        interval: std::time::Duration,
        timeout: std::time::Duration,
    ) -> Result<ConfluenceLongTask> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let task = self
                .get_long_task(task_id)
                .await
                .with_context(|| format!("Failed to read Confluence task {task_id}"))?;
            if task.finished {
                return Ok(task);
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "Confluence task {task_id} has not finished after {} s ({}%)",
                    timeout.as_secs(),
                    task.percentage_complete
                );
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// Builds the watch URL of a page, space or label, optionally scoped to a
    /// specific user's `accountId` (defaults to the authenticated user when
    /// `None`).
    ///
    /// Server and Data Center serve the page and space forms at `/rest/api`,
    /// but name another user by user name or key, and cannot watch a label,
    /// so a personal access token refuses those.
    pub(crate) fn watch_url(
        &self,
        target: WatchTarget<'_>,
        account_id: Option<&str>,
    ) -> Result<String> {
        if let Some(id) = account_id {
            self.require_cloud("Naming a Confluence watcher by account ID", Gap::AccountIds)?;
            self.client.require_account_id("The watcher", id)?;
        }
        if matches!(target, WatchTarget::Label(_)) {
            self.require_cloud("Watching a Confluence label", Gap::CloudOnly)?;
        }
        let (kind, what, value) = target.endpoint();
        let mut url = self
            .client
            .confluence_rest_url(&format!("user/watch/{kind}/{}", path_segment(what, value)?));
        if let Some(id) = account_id {
            url.push_str("?accountId=");
            url.push_str(&query_value(id));
        }
        Ok(url)
    }

    /// Reports whether a user is watching a Confluence page, space or label
    /// (the authenticated user when `account_id` is `None`).
    ///
    /// `GET /wiki/rest/api/user/watch/{content|space|label}/{...}`, or
    /// `/rest/api/user/watch/{content|space}/{...}` on Server and Data Center.
    pub async fn watch_status(
        &self,
        target: WatchTarget<'_>,
        account_id: Option<&str>,
    ) -> Result<ConfluenceWatchStatus> {
        let url = self.watch_url(target, account_id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence watch status")?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence watch status",
        )
        .await
    }

    /// Adds a watcher to a Confluence page, space or label (the authenticated
    /// user when `account_id` is `None`).
    ///
    /// `POST /wiki/rest/api/user/watch/{content|space|label}/{...}`, or
    /// `/rest/api/user/watch/{content|space}/{...}` on Server and Data Center.
    pub async fn add_watcher(
        &self,
        target: WatchTarget<'_>,
        account_id: Option<&str>,
    ) -> Result<()> {
        let url = self.watch_url(target, account_id)?;
        let response = self.client.post_json(&url, &serde_json::json!({})).await?;
        AtlassianClient::ensure_success(response).await?;
        Ok(())
    }

    /// Removes a watcher from a Confluence page, space or label (the
    /// authenticated user when `account_id` is `None`).
    ///
    /// `DELETE /wiki/rest/api/user/watch/{content|space|label}/{...}`, or
    /// `/rest/api/user/watch/{content|space}/{...}` on Server and Data Center.
    pub async fn remove_watcher(
        &self,
        target: WatchTarget<'_>,
        account_id: Option<&str>,
    ) -> Result<()> {
        let url = self.watch_url(target, account_id)?;
        let response = self.client.delete(&url).await?;
        AtlassianClient::ensure_success(response).await?;
        Ok(())
    }

    /// `{content}/restriction/byOperation/{operation}`, after checking the
    /// page ID and that `operation` is `read` or `update`.
    fn restriction_operation_url(&self, content_id: &str, operation: &str) -> Result<String> {
        if !matches!(operation, "read" | "update") {
            anyhow::bail!("Invalid operation {operation:?}: must be \"read\" or \"update\"");
        }
        Ok(format!(
            "{}/restriction/byOperation/{operation}",
            self.content_url(content_id)?
        ))
    }

    /// Resolves the page, operation and user or group of a restriction to the
    /// URL that grants or revokes it.
    ///
    /// Exactly one of `account_id` / `group` must be `Some`. `group` is a group
    /// ID or name: a name is looked up with [`Self::resolve_group`], since
    /// Confluence addresses a group in a restriction only by its ID
    /// (`byGroupId/{groupId}`). The page ID, operation and subject are checked
    /// before any request is sent.
    pub async fn resolve_restriction(
        &self,
        content_id: &str,
        operation: &str,
        account_id: Option<&str>,
        group: Option<&str>,
    ) -> Result<ResolvedRestriction> {
        self.require_cloud("Changing Confluence page restrictions", Gap::CloudOnly)?;
        let base = self.restriction_operation_url(content_id, operation)?;
        match (account_id, group) {
            (Some(acc), None) => {
                self.client.require_account_id("The user", acc)?;
                Ok(ResolvedRestriction {
                    url: format!("{base}/user?accountId={}", query_value(acc)),
                    subject: RestrictionSubject::User(acc.to_string()),
                })
            }
            (None, Some(g)) => {
                // Surrounding whitespace is never part of a group's name or ID.
                let g = g.trim();
                if g.is_empty() {
                    anyhow::bail!("Invalid group: the group name or ID must not be empty");
                }
                let group = self.resolve_group(g).await?;
                Ok(ResolvedRestriction {
                    url: format!("{base}/byGroupId/{}", path_segment("group ID", &group.id)?),
                    subject: RestrictionSubject::Group(group),
                })
            }
            (Some(_), Some(_)) => {
                anyhow::bail!("Specify a user (--account-id) or a group (--group), not both")
            }
            (None, None) => {
                anyhow::bail!("Specify a user (--account-id) or a group (--group)")
            }
        }
    }

    /// Grants a resolved restriction.
    ///
    /// `PUT /wiki/rest/api/content/{id}/restriction/byOperation/{op}/{user?accountId=…|byGroupId/…}`.
    pub async fn grant_restriction(&self, restriction: &ResolvedRestriction) -> Result<()> {
        self.require_cloud("Changing Confluence page restrictions", Gap::CloudOnly)?;
        let response = self
            .client
            .put_json(&restriction.url, &serde_json::json!({}))
            .await?;
        AtlassianClient::ensure_success(response).await?;
        Ok(())
    }

    /// Revokes a resolved restriction.
    ///
    /// `DELETE /wiki/rest/api/content/{id}/restriction/byOperation/{op}/{user?accountId=…|byGroupId/…}`.
    pub async fn revoke_restriction(&self, restriction: &ResolvedRestriction) -> Result<()> {
        self.require_cloud("Changing Confluence page restrictions", Gap::CloudOnly)?;
        let response = self.client.delete(&restriction.url).await?;
        AtlassianClient::ensure_success(response).await?;
        Ok(())
    }

    /// Grants a user or group a restriction for an operation (`read`/`update`)
    /// on a Confluence page, and returns the subject it resolved.
    ///
    /// See [`Self::resolve_restriction`] and [`Self::grant_restriction`].
    pub async fn grant_content_restriction(
        &self,
        content_id: &str,
        operation: &str,
        account_id: Option<&str>,
        group: Option<&str>,
    ) -> Result<RestrictionSubject> {
        let restriction = self
            .resolve_restriction(content_id, operation, account_id, group)
            .await?;
        self.grant_restriction(&restriction).await?;
        Ok(restriction.subject)
    }

    /// Revokes a user's or group's restriction for an operation on a page,
    /// and returns the subject it resolved.
    ///
    /// See [`Self::resolve_restriction`] and [`Self::revoke_restriction`].
    pub async fn revoke_content_restriction(
        &self,
        content_id: &str,
        operation: &str,
        account_id: Option<&str>,
        group: Option<&str>,
    ) -> Result<RestrictionSubject> {
        let restriction = self
            .resolve_restriction(content_id, operation, account_id, group)
            .await?;
        self.revoke_restriction(&restriction).await?;
        Ok(restriction.subject)
    }

    /// Searches groups by name: `GET /wiki/rest/api/group/picker`.
    ///
    /// Confluence matches `query` anywhere in a name, ignoring case; an empty
    /// query matches every group. `limit` caps the results, 0 meaning
    /// unlimited. Follows `_links.next` until the limit is reached or there is
    /// no next page.
    pub async fn search_groups(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<ConfluenceGroupSearchResults> {
        self.require_cloud("Searching Confluence groups", Gap::CloudOnly)?;
        let wanted = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };
        // One more than is wanted, so a full result can tell whether there are more.
        let page_size = wanted.saturating_add(1).min(GROUP_PAGE_LIMIT);
        let mut url = format!(
            "{}/wiki/rest/api/group/picker?query={}&limit={page_size}",
            self.client.instance_url(),
            query_value(query)
        );
        let mut groups = Vec::new();
        let mut visited = HashSet::from([url.clone()]);
        let mut has_more = false;
        loop {
            let response = self
                .client
                .get_json(&url)
                .await
                .context("Failed to search Confluence groups")?;
            let page: ConfluenceGroupPickerResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence group search response",
            )
            .await?;
            for group in page.results {
                if groups.len() == wanted {
                    has_more = true;
                    break;
                }
                groups.push(group);
            }
            // A next link alone does not say there are more: the limit can
            // fall at the end of a page, so the next page is read to see.
            let Some(next) = page.links.and_then(|l| l.next).filter(|_| !has_more) else {
                break;
            };
            url = confluence_next_url(self.client.instance_url(), &next);
            if !visited.insert(url.clone()) {
                anyhow::bail!(
                    "Incomplete listing of Confluence groups: Confluence repeated a next-page link"
                );
            }
        }
        let total = u32::try_from(groups.len()).unwrap_or(u32::MAX);
        Ok(ConfluenceGroupSearchResults {
            groups,
            total,
            has_more,
        })
    }

    /// Looks a group up by ID: `GET /wiki/rest/api/group/by-id?id=`. Returns
    /// `None` when no group has that ID.
    pub async fn get_group_by_id(&self, id: &str) -> Result<Option<ConfluenceGroup>> {
        self.require_cloud("Looking up a Confluence group", Gap::CloudOnly)?;
        let url = format!(
            "{}/wiki/rest/api/group/by-id?id={}",
            self.client.instance_url(),
            query_value(id)
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the Confluence group")?;
        if response.status().as_u16() == 404 {
            return Ok(None);
        }
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence group response",
        )
        .await
        .map(Some)
    }

    /// Resolves a group ID or name to the group.
    ///
    /// A value shaped like a group ID (a UUID) is looked up by ID first; when
    /// no group has that ID, or the value is not ID-shaped, it is taken as a
    /// name. A name must match exactly one group: an exact match wins over one
    /// that differs only in case, and no match or several are errors.
    pub async fn resolve_group(&self, value: &str) -> Result<ConfluenceGroup> {
        let id_shaped = looks_like_group_id(value);
        if id_shaped {
            if let Some(group) = self.get_group_by_id(value).await? {
                return Ok(group);
            }
        }
        let found = self.search_groups(value, 0).await?.groups;
        let exact: Vec<&ConfluenceGroup> = found.iter().filter(|g| g.name == value).collect();
        let matches = if exact.is_empty() {
            let lower = value.to_lowercase();
            found
                .iter()
                .filter(|g| g.name.to_lowercase() == lower)
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [group] => Ok((*group).clone()),
            [] => {
                let what = if id_shaped { "ID or name" } else { "name" };
                anyhow::bail!(
                    "No Confluence group has the {what} {value:?}. \
                     List groups with `jiraiya confluence group search --query TEXT` \
                     (MCP `confluence_group_search`)."
                )
            }
            several => {
                let listed: Vec<String> = several
                    .iter()
                    .map(|g| format!("{} ({})", g.name, g.id))
                    .collect();
                anyhow::bail!(
                    "{} Confluence groups are named {value:?}: {}. Pass the group's ID instead.",
                    several.len(),
                    listed.join(", ")
                )
            }
        }
    }

    /// Fetches a page's metadata after a move.
    async fn fetch_moved_page(&self, id: &str) -> Result<ConfluencePageResponse> {
        let response = self
            .client
            .get_json(&self.page_url(id)?)
            .await
            .context("Failed to fetch the moved Confluence page")?;

        let response = AtlassianClient::ensure_success(response).await?;

        response
            .json()
            .await
            .context("Failed to parse Confluence page response")
    }

    /// The title and parent of a folder, whiteboard or other content served by
    /// v2 `collection`, after a move.
    async fn fetch_moved_container(
        &self,
        collection: &str,
        content_id: &str,
    ) -> Result<(String, Option<String>)> {
        let response = self
            .client
            .get_json(&self.container_url(collection, content_id)?)
            .await
            .context("Failed to fetch the moved Confluence content")?;
        let content: ConfluenceChildEntry = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence content response",
        )
        .await?;
        Ok((content.title, content.parent_id))
    }

    /// `{instance}/wiki/api/v2/{collection}/{id}`, with the ID encoded as one
    /// path segment.
    fn container_url(&self, collection: &str, content_id: &str) -> Result<String> {
        Ok(format!(
            "{}/wiki/api/v2/{collection}/{}",
            self.client.instance_url(),
            path_segment("content ID", content_id)?
        ))
    }

    /// Returns a page's ancestor IDs, from the root down to its parent.
    ///
    /// The v2 page endpoint has no way to include them, so they are read as
    /// [`Self::get_container_ancestors`] reads any content's: an ancestor of a
    /// page can be a folder.
    async fn get_ancestor_ids(&self, page_id: &str) -> Result<Vec<String>> {
        let ancestors = self.get_container_ancestors("pages", page_id).await?;
        Ok(ancestors.into_iter().map(|ancestor| ancestor.id).collect())
    }

    /// Fails, before anything is sent, when deleting a page or blog post
    /// (with `draft`, discarding a draft) has no form on the site: on Server
    /// and Data Center, discarding a draft.
    pub fn ensure_removal_supported(&self, draft: bool) -> Result<()> {
        if draft {
            self.require_cloud("Discarding a Confluence draft", Gap::V1Form)?;
        }
        Ok(())
    }

    /// The title, status, version and parent of page or blog post `id`, read
    /// before deleting it is confirmed, and again after. Its body is not read.
    ///
    /// On Server and Data Center
    /// `GET /rest/api/content/{id}?status=any&expand=version` gives all but
    /// the parent, which is not read.
    pub async fn removal_subject(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<RemovalSubject> {
        if self.client.is_confluence_server_dc() {
            return self.v1_removal_subject(content_type, id).await;
        }
        let response = self
            .client
            .get_json(&self.content_v2_url(content_type, id)?)
            .await?;
        if response.status().as_u16() == 404 {
            // The 404 stays beneath the message, so that
            // [`Self::hint_content_type`] can tell the ID may be the other
            // content type's.
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow::Error::from(AtlassianError::ApiRequestFailed {
                status: 404,
                body,
            })
            .context(format!(
                "{} {id} not found or insufficient permissions. \
                 Confluence returns 404 when the API user cannot see the {content_type}.",
                content_type.capitalized()
            )));
        }
        let item: ConfluencePageStatus = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence content response",
        )
        .await?;
        Ok(RemovalSubject {
            title: item.title.clone(),
            status: item.status.clone().unwrap_or_else(|| "current".to_string()),
            version: item.version.as_ref().map(|version| version.number),
            live_doc: item.is_live_doc(),
            parent: item.parent(),
        })
    }

    /// Where the pages and folders under `content_type` content go when
    /// `removal` deletes it from under `parent`: up to that parent, or to the
    /// top level of the space.
    ///
    /// `None` when there is nothing to say: a blog post holds nothing, a page
    /// being purged from the trash lost them when it was trashed, what a
    /// discarded draft's become is not known, and on Server and Data Center
    /// the parent is not read.
    pub fn children_move(
        &self,
        content_type: ConfluenceContentType,
        removal: ContentRemoval,
        parent: Option<&ContentParent>,
    ) -> Option<ChildrenMove> {
        let restorable = match removal {
            ContentRemoval::Trash => true,
            ContentRemoval::TrashThenPurge => false,
            ContentRemoval::Purge | ContentRemoval::Discard => return None,
        };
        if !content_type.is_page() || self.client.is_confluence_server_dc() {
            return None;
        }
        Some(ChildrenMove {
            to: parent.map_or_else(
                || "the top level of the space".to_string(),
                ToString::to_string,
            ),
            restorable,
        })
    }

    /// The path of each `DELETE` that `removal` of page or blog post `id`
    /// sends, in order: under `/wiki/api/v2` on Confluence Cloud, and on
    /// Server and Data Center under `/rest/api/content`, after any context
    /// path the instance URL has.
    pub fn removal_paths(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        removal: ContentRemoval,
    ) -> Result<Vec<String>> {
        let (path, queries) = if self.client.is_confluence_server_dc() {
            (
                request_path(&self.content_url(id)?),
                server_dc::v1_queries(removal),
            )
        } else {
            let what = match content_type {
                ConfluenceContentType::Page => "page ID",
                ConfluenceContentType::BlogPost => "blog post ID",
            };
            (
                format!(
                    "/wiki/api/v2/{}/{}",
                    content_type.collection(),
                    path_segment(what, id)?
                ),
                removal.queries(),
            )
        };
        Ok(queries
            .iter()
            .map(|query| match query {
                Some(query) => format!("{path}?{query}"),
                None => path.clone(),
            })
            .collect())
    }

    /// Deletes a Confluence page: moves it to the trash, or with `purge`
    /// deletes it permanently.
    ///
    /// The v2 API deletes each kind of page its own way, so the page is read
    /// first: a purge applies only to a trashed page, so a current page is
    /// trashed first and then purged; a page already in the trash can only be
    /// purged; and a draft that has never been published is refused, since
    /// Confluence would delete it permanently (`draft=true`) rather than move
    /// it to the trash: [`Self::discard_draft`] does that.
    pub async fn delete_page(&self, id: &str, purge: bool) -> Result<()> {
        self.delete_content(ConfluenceContentType::Page, id, purge)
            .await
    }

    /// Deletes a Confluence blog post, as [`Self::delete_page`] deletes a
    /// page.
    pub async fn delete_blog_post(&self, id: &str, purge: bool) -> Result<()> {
        self.delete_content(ConfluenceContentType::BlogPost, id, purge)
            .await
    }

    /// Moves a page or blog post to the trash, or with `purge` deletes it
    /// permanently.
    ///
    /// It is read first, and deleted as [`ContentRemoval::plan`] decides from
    /// its status: a draft, and without `purge` a trashed item, are refused
    /// before anything is sent.
    pub async fn delete_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        purge: bool,
    ) -> Result<()> {
        let (removal, parent) = self.plan_removal(content_type, id, purge, false).await?;
        self.send_removal(content_type, id, removal, parent.as_ref())
            .await
    }

    /// Reads page or blog post `id` and plans deleting it (with `draft`,
    /// discarding it) from its status, without sending anything. The plan
    /// comes with the page or folder the content sits under, which is not read
    /// on Server and Data Center (see [`former_parent_note`]).
    pub async fn plan_removal(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        purge: bool,
        draft: bool,
    ) -> Result<(ContentRemoval, Option<ContentParent>)> {
        self.ensure_removal_supported(draft)?;
        let (status, parent) = self.content_state(content_type, id).await?;
        let removal = ContentRemoval::plan(content_type, id, &status, purge, draft)?;
        Ok((removal, parent))
    }

    /// Sends the `DELETE` requests of `removal`, planned by
    /// [`Self::plan_removal`], in order. Only a purge follows another
    /// request, the move to the trash, so its failure says the item was left
    /// in the trash, and names the `parent` the plan read (see
    /// [`former_parent_note`]). A cancelled call ([`interrupt::requested`])
    /// sends no purge or discard, and fails with [`Cancelled`], also when the
    /// cancel arrives while an OAuth token is refreshed for the request
    /// (rust-works/jiraiya#710).
    pub async fn send_removal(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        removal: ContentRemoval,
        parent: Option<&ContentParent>,
    ) -> Result<()> {
        self.ensure_removal_supported(removal == ContentRemoval::Discard)?;
        if self.client.is_confluence_server_dc() {
            return self
                .v1_remove(id, content_type.capitalized(), removal)
                .await;
        }
        for (i, query) in removal.queries().iter().enumerate() {
            let check =
                || ensure_removal_not_stopped(removal, i, content_type.capitalized(), id, parent);
            check()?;
            let sent = self
                .send_content_delete(content_type, id, *query, check)
                .await;
            if i == 0 {
                sent?;
            } else {
                sent.with_context(|| {
                    let note = former_parent_note(ContentRemoval::Trash, parent)
                        .map(|note| format!(". {note}"))
                        .unwrap_or_default();
                    format!(
                        "{} {id} was moved to the trash but not purged{note}",
                        content_type.capitalized()
                    )
                })?;
            }
        }
        Ok(())
    }

    /// The status of page or blog post `id` (`current` when Confluence does
    /// not say), with the page or folder it sits under, read before it is
    /// deleted or discarded. See [`Self::removal_subject`].
    async fn content_state(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<(String, Option<ContentParent>)> {
        let subject = self.removal_subject(content_type, id).await?;
        Ok((subject.status, subject.parent))
    }

    /// `DELETE /wiki/api/v2/{pages,blogposts}/{id}`, with `query` when given,
    /// unless `check` fails just before it goes out.
    async fn send_content_delete(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        query: Option<&str>,
        check: impl Fn() -> Result<()> + Send + Sync,
    ) -> Result<()> {
        let mut url = self.content_v2_url(content_type, id)?;
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }

        let response = self.client.delete_checked(&url, check).await?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            if status == 404 {
                let what = content_type.capitalized();
                anyhow::bail!(
                    "{what} {id} not found or insufficient permissions. \
                     Confluence returns 404 when the API user lacks space-level delete permission. \
                     Check Space Settings > Permissions."
                );
            }
            return Err(AtlassianError::ApiRequestFailed { status, body }.into());
        }

        Ok(())
    }

    /// Discards draft `id`, a page that has never been published. Confluence
    /// deletes it permanently: a discarded draft does not go to the trash.
    ///
    /// Any other page is refused before anything is sent (see
    /// [`ensure_discardable`]).
    pub async fn discard_draft(&self, id: &str) -> Result<()> {
        self.discard_content(ConfluenceContentType::Page, id).await
    }

    /// Discards draft `id`, a page or blog post that has never been
    /// published, with `DELETE /wiki/api/v2/{pages,blogposts}/{id}?draft=true`.
    /// Confluence deletes it permanently: a discarded draft does not go to the
    /// trash.
    ///
    /// The item is read first, and anything that is not a draft is refused
    /// before anything is sent (see [`ensure_discardable`]).
    pub async fn discard_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<()> {
        let (removal, _) = self.plan_removal(content_type, id, false, true).await?;
        self.send_removal(content_type, id, removal, None).await
    }

    /// The title, status and body of page or blog post `id`, the body as
    /// Confluence holds it. Neither the space is read nor the body parsed, so
    /// that nothing a discard does not need can stop it.
    pub(crate) async fn held_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<HeldContent> {
        let page = self
            .fetch_content(content_type, id, "?body-format=atlas_doc_format")
            .await?;
        Ok(HeldContent {
            title: page.title,
            status: page.status,
            body: page
                .body
                .and_then(|body| body.atlas_doc_format)
                .map(|adf| adf.value),
        })
    }

    /// Fetches page or blog post `id` as the v2 API reports it, with `query`
    /// (such as `?body-format=atlas_doc_format`) appended.
    async fn fetch_content(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        query: &str,
    ) -> Result<ConfluencePageResponse> {
        let url = format!("{}{query}", self.content_v2_url(content_type, id)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {content_type}"))?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            content_type.parse_failure(),
        )
        .await
    }

    /// Reads the Confluence editor's draft of page or blog post `id`
    /// (`get-draft=true`); `None` when it has none, as a page published from a
    /// draft does not until it is edited.
    pub(crate) async fn editor_draft_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<Option<EditorDraft>> {
        // A site this cannot be read from refuses the write itself.
        if self
            .require_cloud("Writing a Confluence page or blog post", Gap::RichText)
            .is_err()
        {
            return Ok(None);
        }
        let url = format!(
            "{}?get-draft=true&body-format=atlas_doc_format",
            self.content_v2_url(content_type, id)?
        );
        let response = self.client.get_json(&url).await.with_context(|| {
            format!("Failed to fetch the editor's draft of a Confluence {content_type}")
        })?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let page: ConfluencePageResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            content_type.parse_failure(),
        )
        .await?;
        // Published content in the answer is not a draft of its own.
        Ok(
            (page.status == PageStatus::Draft.as_str()).then(|| EditorDraft {
                live_doc: page.is_live_doc(),
                title: page.title,
                body: page
                    .body
                    .and_then(|body| body.atlas_doc_format)
                    .map(|adf| adf.value),
            }),
        )
    }

    /// Plans publishing draft `id`, a page that has never been published: its
    /// title and body become version 1 of the published page, the version
    /// Confluence requires a first publish to carry.
    ///
    /// See [`Self::plan_publish_of`].
    pub async fn plan_publish(&self, id: &str) -> Result<PageUpdate> {
        self.plan_publish_of(ConfluenceContentType::Page, id, None)
            .await
    }

    /// Plans publishing draft `id`, a page or blog post that has never been
    /// published: its title and body become version 1 of the published item,
    /// the version Confluence requires a first publish to carry.
    ///
    /// Published content is refused. Its unpublished changes live in the
    /// editor's draft (`get-draft=true`), which Confluence does not keep in
    /// step with changes made through the API: it can hold an older title or
    /// body, or text garbled by merging a published change into it, and
    /// publishing it would silently replace the content with that. Nothing
    /// tells such a draft from a current one (rust-works/jiraiya#104): its
    /// `ncsStepVersion` was seen equal to the published item's when stale
    /// and higher when untouched, and its `createdAt` follows every change.
    /// Nor does the API publish the draft itself: v2 publishes only the title
    /// and body it is sent, and v1's `PUT content/{id}?status=draft`
    /// publishes the draft's title over the old body.
    ///
    /// Trashed or archived content is refused too, and so is a draft whose
    /// title is taken: by another current or archived page of the space for
    /// a page, and for a blog post by another blog post of the space
    /// published on the date the draft would be (today, in the site's time
    /// zone). Confluence would refuse to publish it. When that date cannot be
    /// told, a blog post's title is not checked, and
    /// [`PageUpdate::unchecked`] says why.
    pub async fn plan_publish_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        hint: Option<ContentTypeHint>,
    ) -> Result<PageUpdate> {
        self.require_cloud("Publishing a Confluence draft", Gap::RichText)?;
        let draft = self
            .fetch_content(content_type, id, "?body-format=atlas_doc_format")
            .await;
        let draft = self.hint_first_read(draft, content_type, id, hint).await?;
        let what = content_type.capitalized();
        match draft.status.as_str() {
            "draft" => {}
            "current" if draft.is_live_doc() => anyhow::bail!(
                "{what} {id} is already published, so nothing was published: only a draft that \
                 has never been published can be. It is a live doc, whose edits Confluence \
                 publishes by itself, about half a minute after they are made"
            ),
            "current" => anyhow::bail!(
                "{what} {id} is already published, so nothing was published: only a draft that \
                 has never been published can be. The API cannot publish a published \
                 {content_type}'s unpublished changes: publish them in the Confluence editor \
                 after checking them there, as a change made through the API can leave the \
                 editor's draft out of date"
            ),
            other => {
                return Err(AtlassianError::PageNotWritable {
                    content_type,
                    page_id: id.to_string(),
                    status: other.to_string(),
                }
                .into())
            }
        }
        let body = draft
            .body
            .and_then(|body| body.atlas_doc_format)
            .map(|adf| adf.value)
            .with_context(|| format!("Confluence returned no body for draft {id}"))?;
        // The body goes back as read, so media Confluence could not find in
        // it would be unlinked. One that cannot be parsed is sent unchecked,
        // as before.
        if let Ok(adf) = AdfDocument::from_json_str(&body) {
            check_unknown_media(
                &adf,
                BodyWrite::Publish,
                content_type,
                id,
                OnUnknownMedia::Refuse(Some(
                    "write the draft with `--unlink-media` (`unlink_media: true` over MCP) first, \
                     which keeps it a draft, then publish it",
                )),
            )?;
        }
        let scope = match content_type {
            ConfluenceContentType::Page => TitleScope::Pages,
            ConfluenceContentType::BlogPost => {
                TitleScope::BlogPosts(self.new_blog_post_date(blog_date::now()).await)
            }
        };
        let unchecked = self
            .check_title_free_in(
                scope,
                id,
                &draft.space_id,
                &draft.title,
                &format!("{what} {id} was not published"),
                "Give the draft a free title first (a write keeps it a draft)",
            )
            .await?;
        // A draft has only version 1 until it is published.
        Ok(PageUpdate {
            content_type,
            page_id: id.to_string(),
            title: draft.title.clone(),
            version: 1,
            based_on: 1,
            unchecked,
            from_trash: false,
            request: status_update(id, draft.title, body, 1),
        })
    }

    /// Plans restoring page `id` from the trash. See
    /// [`Self::plan_trash_restore_of`].
    pub async fn plan_trash_restore(&self, id: &str) -> Result<PageUpdate> {
        self.plan_trash_restore_of(ConfluenceContentType::Page, id, None)
            .await
    }

    /// Plans restoring page or blog post `id` from the trash. Anything that
    /// is not in the trash is refused, and so is an item whose title has been
    /// taken since: for a page by another current or archived page of the
    /// space, for a blog post by another current blog post of the space of
    /// the same date (the date its web link carries).
    ///
    /// Confluence would refuse to restore either, with an HTTP 409 that does
    /// not mention the title (see [`Self::send_page_update`]). A restore of
    /// such a blog post has also been seen accepted, leaving two blog posts
    /// with one title on a date, a state its creates and publishes refuse to
    /// reach (rust-works/jiraiya#664). When a blog post's link carries no
    /// date, its title is not checked, and [`PageUpdate::unchecked`] says
    /// why.
    ///
    /// The item returns with its old title, body and version number:
    /// Confluence changes only its status, and ignores the title and body that
    /// the update must carry. A page does not return to its old place:
    /// Confluence forgets a trashed page's parent, puts the restored page
    /// under the space's home page, and ignores a parent sent with the update
    /// (see [`Self::restored_placement`]).
    pub async fn plan_trash_restore_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        hint: Option<ContentTypeHint>,
    ) -> Result<PageUpdate> {
        self.require_cloud(
            "Restoring a Confluence page or blog post from the trash",
            Gap::RichText,
        )?;
        let page = self
            .fetch_content(content_type, id, "?body-format=atlas_doc_format")
            .await;
        let page = self.hint_first_read(page, content_type, id, hint).await?;
        let what = content_type.capitalized();
        if page.status != "trashed" {
            anyhow::bail!(
                "{what} {id} is {}, not in the trash: only a trashed {content_type} can be \
                 restored from it",
                page.status
            );
        }
        let (scope, remedy) = match content_type {
            ConfluenceContentType::Page => (
                TitleScope::Pages,
                "Rename that page first, or move it to another space",
            ),
            ConfluenceContentType::BlogPost => (
                TitleScope::of_link(&page),
                "Rename that blog post first, or move it to the trash",
            ),
        };
        let unchecked = self
            .check_title_free_in(
                scope,
                id,
                &page.space_id,
                &page.title,
                &format!("{what} {id} was not restored from the trash"),
                remedy,
            )
            .await?;
        let current_version = page.version.as_ref().map_or(1, |v| v.number);
        let version = current_version.saturating_add(1);
        let body = page
            .body
            .and_then(|body| body.atlas_doc_format)
            .map_or_else(|| EMPTY_ADF.to_string(), |adf| adf.value);

        Ok(PageUpdate {
            content_type,
            page_id: id.to_string(),
            title: page.title.clone(),
            version,
            based_on: current_version,
            unchecked,
            from_trash: true,
            request: status_update(id, page.title, body, version),
        })
    }

    /// What the result of restoring page `id` from the trash says about where
    /// it is now, read back from Confluence (the answer to the restore itself
    /// names no parent), with `move_with`, the caller's way to move it.
    ///
    /// The page is already restored, so a failed read does not fail: it is
    /// returned as the second value, a warning, and the advice stands alone.
    pub async fn restored_placement(&self, id: &str, move_with: &str) -> (String, Option<String>) {
        let (place, warning) = match self.content_state(ConfluenceContentType::Page, id).await {
            Ok((_, Some(parent))) => (
                format!("It is now under {parent}. {RESTORED_PAGE_PLACE}"),
                None,
            ),
            Ok((_, None)) => (
                "Confluence reports no parent for it, and does not say where it was before."
                    .to_string(),
                None,
            ),
            Err(error) => (
                RESTORED_PAGE_PLACE.to_string(),
                Some(format!(
                    "Page {id} was restored from the trash, but where it is now could not be \
                     read: {error:#}"
                )),
            ),
        };
        (format!("{place} To move it, {move_with}."), warning)
    }

    /// Sends a planned publish or restore from the trash, to the collection
    /// of its content type.
    ///
    /// Confluence refuses a restore whose title has been taken with an HTTP
    /// 409 that gives no reason, so such an answer to a restore says what it
    /// usually means.
    pub async fn send_page_update(&self, update: &PageUpdate) -> Result<()> {
        self.require_cloud("Writing a Confluence page or blog post", Gap::RichText)?;
        let url = self.content_v2_url(update.content_type, &update.page_id)?;
        let response = self
            .client
            .put_json(&url, &update.request)
            .await
            .with_context(|| format!("Failed to update Confluence {}", update.content_type))?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence page status update non-success");
            // The page moved on between the read and this request.
            if is_version_conflict(status, &body) {
                return Err(AtlassianError::VersionConflict {
                    content_type: update.content_type,
                    page_id: update.page_id.clone(),
                    based_on: update.based_on,
                    current: None,
                }
                .into());
            }
            let refused = anyhow::Error::new(AtlassianError::ApiRequestFailed { status, body });
            if status == 409 && update.from_trash {
                return Err(refused.context(trash_restore_refused(update)));
            }
            return Err(refused);
        }
        Ok(())
    }

    /// Plans restoring `version` of page `id`. See
    /// [`Self::plan_version_restore_of`].
    pub async fn plan_version_restore(
        &self,
        id: &str,
        version: u32,
        message: Option<&str>,
        restore_title: bool,
    ) -> Result<VersionRestore> {
        self.plan_version_restore_of(
            ConfluenceContentType::Page,
            id,
            version,
            message,
            restore_title,
            None,
        )
        .await
    }

    /// `restore` with the title and body the page or blog post has now, read
    /// as its plan reads them, so that what depends on them can be checked
    /// again (rust-works/jiraiya#555).
    ///
    /// A restore is not conditional on a version, so it is refused here when
    /// the page or blog post is no longer at the version the plan read
    /// (rust-works/jiraiya#652). It also fails when it is no longer published,
    /// and when the title it brings back has been taken since the plan.
    /// [`VersionRestore::unchecked`] says why that title was not checked this
    /// time, if it was not.
    ///
    /// The second value says whether the content is a live doc, which may
    /// have changed without leaving that version.
    pub(crate) async fn reread_version_restore(
        &self,
        restore: &VersionRestore,
    ) -> Result<(VersionRestore, bool)> {
        let content_type = restore.content_type;
        let page = self
            .fetch_content(
                content_type,
                &restore.page_id,
                "?body-format=atlas_doc_format",
            )
            .await?;
        require_restorable_version(content_type, &restore.page_id, &page.status)?;
        let current_version = page.version.as_ref().map_or(1, |v| v.number);
        if current_version != restore.current_version {
            anyhow::bail!(
                "Refusing to restore version {} of {content_type} {}: it was at version {} when \
                 the restore was planned, and is at version {current_version} now, so the restore \
                 would replace a change you have not been shown. Nothing was restored: look at \
                 the {content_type}, then run the restore again",
                restore.version,
                restore.page_id,
                restore.current_version
            );
        }
        let unchecked = match &restore.restored_title {
            Some(title) => {
                self.check_restored_title(content_type, &page, restore.version, title)
                    .await?
            }
            None => None,
        };
        let live_doc = page.is_live_doc();
        let now = VersionRestore {
            title: page.title,
            live_doc,
            unchecked,
            current_body: adf_text(page.body),
            ..restore.clone()
        };
        Ok((now, live_doc))
    }

    /// Plans restoring `version` of page or blog post `id` on the server,
    /// which makes a new version with that version's body (and, with
    /// `restore_title`, its title). `message` describes the new version.
    ///
    /// The item must be published, and `version` earlier than its current
    /// one. With `restore_title`, the title that version had must not be held
    /// by another current or archived page of the space, for a page, or by
    /// another current blog post of the space of the post's date, for a blog
    /// post: Confluence restores it regardless, leaving two of them with the
    /// same title, a state its other writes refuse to reach. When a blog
    /// post's link carries no date, its restored title is not checked, and
    /// [`VersionRestore::unchecked`] says why.
    pub async fn plan_version_restore_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: u32,
        message: Option<&str>,
        restore_title: bool,
        hint: Option<ContentTypeHint>,
    ) -> Result<VersionRestore> {
        self.require_cloud(
            "Restoring an earlier version of a Confluence page or blog post",
            Gap::CloudOnly,
        )?;
        // The body is read for the inline-comment check of the restore.
        let page = self
            .fetch_content(content_type, id, "?body-format=atlas_doc_format")
            .await;
        let page = self.hint_first_read(page, content_type, id, hint).await?;
        require_restorable_version(content_type, id, &page.status)?;
        let what = content_type.capitalized();
        let current_version = page.version.as_ref().map_or(1, |v| v.number);
        if current_version <= 1 {
            anyhow::bail!(
                "{what} {id} has only version {current_version}, so there is no earlier version \
                 to restore"
            );
        }
        if version == 0 || version >= current_version {
            anyhow::bail!(
                "Cannot restore version {version} of {content_type} {id}: it is at version \
                 {current_version}, so the version restored must be from 1 to {}",
                current_version - 1
            );
        }
        let (restored_title, unchecked) = if restore_title {
            let (title, unchecked) = self.restored_title(content_type, &page, version).await?;
            (Some(title), unchecked)
        } else {
            (None, None)
        };

        let live_doc = page.is_live_doc();
        Ok(VersionRestore {
            content_type,
            page_id: id.to_string(),
            live_doc,
            title: page.title,
            restored_title,
            current_version,
            version,
            unchecked,
            current_body: adf_text(page.body),
            request: ConfluenceVersionRestoreRequest {
                operation_key: "restore",
                params: ConfluenceVersionRestoreParams {
                    version_number: version,
                    message: message.map(str::to_string),
                    restore_title,
                },
            },
        })
    }

    /// The title `version` of `current` (a page or blog post as it is now)
    /// had, which restoring it with its title brings back, with why it was
    /// not checked, if it was not. Fails when that title is taken (see
    /// [`Self::plan_version_restore_of`]).
    async fn restored_title(
        &self,
        content_type: ConfluenceContentType,
        current: &ConfluencePageResponse,
        version: u32,
    ) -> Result<(String, Option<String>)> {
        let old = self
            .fetch_content(content_type, &current.id, &format!("?version={version}"))
            .await?;
        let unchecked = self
            .check_restored_title(content_type, current, version, &old.title)
            .await?;
        Ok((old.title, unchecked))
    }

    /// Fails when `title`, which restoring `version` of `current` brings back,
    /// is taken, and returns why it was not checked, if it was not.
    async fn check_restored_title(
        &self,
        content_type: ConfluenceContentType,
        current: &ConfluencePageResponse,
        version: u32,
        title: &str,
    ) -> Result<Option<String>> {
        let id = current.id.as_str();
        // The item holds its current title, so an unchanged one is free.
        if title == current.title {
            return Ok(None);
        }
        let (scope, holder) = match content_type {
            ConfluenceContentType::Page => (TitleScope::Pages, "page"),
            ConfluenceContentType::BlogPost => (TitleScope::of_link(current), "blog post"),
        };
        self.check_title_free_in(
            scope,
            id,
            &current.space_id,
            title,
            &format!("Version {version} of {content_type} {id} was not restored"),
            &format!("Rename that {holder} first, or restore the version without its title"),
        )
        .await
    }

    /// The body (ADF JSON) of `version` of page or blog post `id` as
    /// Confluence stores it, which restoring that version brings back;
    /// `None` when it has none.
    pub(crate) async fn body_at_version_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: u32,
    ) -> Result<Option<String>> {
        self.require_cloud(
            "Reading an earlier version of a Confluence page or blog post",
            Gap::RichText,
        )?;
        let page = self
            .fetch_content(
                content_type,
                id,
                &format!("?version={version}&body-format=atlas_doc_format"),
            )
            .await?;
        Ok(page
            .body
            .and_then(|body| body.atlas_doc_format)
            .map(|adf| adf.value))
    }

    /// Sends a planned version restore, returning the number of the version
    /// it made.
    pub async fn send_version_restore(&self, restore: &VersionRestore) -> Result<u32> {
        self.require_cloud(
            "Restoring an earlier version of a Confluence page or blog post",
            Gap::CloudOnly,
        )?;
        let url = format!(
            "{}{}",
            self.client.instance_url(),
            version_restore_path(&restore.page_id)?
        );
        let response = self
            .client
            .post_json(&url, &restore.request)
            .await
            .with_context(|| {
                format!(
                    "Failed to restore Confluence {} version",
                    restore.content_type
                )
            })?;
        let restored: ConfluenceVersionRestoreResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence version restore response",
        )
        .await?;
        Ok(restored.number)
    }

    /// Lists the direct children of a page: its child pages, and the folders,
    /// whiteboards, databases and other content that can hold pages. Only
    /// current content is listed.
    ///
    /// `content_id` may name any of those types. A page is assumed, and the
    /// others are tried when there is no such page. A type an OAuth login is
    /// then refused the listing of, as it may be for slides, whose endpoint
    /// Atlassian does not publish, does not replace the page's "not found".
    pub async fn get_children(&self, content_id: &str) -> Result<Vec<ChildPage>> {
        if self.client.is_confluence_server_dc() {
            return self.v1_children(content_id).await;
        }
        let mut not_found = None;
        let mut refused = None;
        for (content_type, collection) in TREE_COLLECTIONS {
            match self.list_direct_children(collection, content_id).await {
                Err(error) if is_not_found(&error) => {
                    // The first error is the one about the page.
                    not_found.get_or_insert(error);
                }
                // The login lists a page's children, so this refusal is of
                // one other type alone.
                Err(error) if not_found.is_some() && is_scope_mismatch(&error) => {
                    refused.get_or_insert(content_type);
                }
                result => return result,
            }
        }
        let error = not_found.unwrap_or_else(|| anyhow::anyhow!("Content {content_id} not found"));
        Err(match refused {
            Some(content_type) => error.context(format!(
                "No content {content_id} was found, and whether it is a {content_type} could not \
                 be told: Atlassian refused this OAuth login that listing"
            )),
            None => error,
        })
    }

    /// [`Self::get_children`] for content whose type is already known, as it is
    /// for anything returned by a listing.
    pub async fn get_children_of(
        &self,
        content_id: &str,
        content_type: &str,
    ) -> Result<Vec<ChildPage>> {
        if self.client.is_confluence_server_dc() {
            if content_type == PAGE_CONTENT_TYPE {
                return self.v1_children(content_id).await;
            }
            anyhow::bail!(
                "Cannot list the children of {content_id}: Confluence Server/Data Center have no \
                 {content_type:?} content"
            );
        }
        let Some((_, collection)) = TREE_COLLECTIONS
            .iter()
            .find(|(known, _)| *known == content_type)
        else {
            anyhow::bail!(
                "Cannot list the children of {content_id}: unsupported content type \
                 {content_type:?}"
            );
        };
        self.list_direct_children(collection, content_id).await
    }

    /// Drains `/wiki/api/v2/{collection}/{id}/direct-children`.
    async fn list_direct_children(
        &self,
        collection: &str,
        content_id: &str,
    ) -> Result<Vec<ChildPage>> {
        let url = format!(
            "{}/wiki/api/v2/{collection}/{}/direct-children?limit=250",
            self.client.instance_url(),
            path_segment("content ID", content_id)?
        );
        let children: Vec<ConfluenceChildEntry> = self.drain_listing(url, "child pages").await?;

        Ok(children
            .into_iter()
            // The listing includes drafts.
            .filter(|child| is_current(child.status.as_deref()))
            .map(|child| ChildPage {
                id: child.id,
                content_type: child
                    .content_type
                    .unwrap_or_else(|| PAGE_CONTENT_TYPE.to_string()),
                title: child.title,
                status: child.status.unwrap_or_default(),
                parent_id: Some(content_id.to_string()),
                space_key: None,
            })
            .collect())
    }

    /// The folder, whiteboard, database or other container of pages called
    /// `content_id`, for an ID that `not_a_page` says is no page's. `None` if
    /// that error is not "not found", or nothing current has the ID.
    ///
    /// Each type has its own read, and an OAuth login can be refused one for
    /// lack of its scope: the default login is, for whiteboards, databases and
    /// embeds. The other types are still asked. When none of those has the ID,
    /// the published read of a blog post, and else the v1 content read, neither
    /// of which needs those scopes, say what it is.
    ///
    /// # Errors
    ///
    /// [`AtlassianError::OAuthScopeMismatch`], naming the scopes, when the ID
    /// is of a type whose read was refused, or may be because the v1 read is
    /// refused, not found or gone, or does not say. Any other failure of a
    /// read, the v1 read included.
    pub async fn find_container(
        &self,
        content_id: &str,
        not_a_page: &anyhow::Error,
    ) -> Result<Option<ChildPage>> {
        self.require_cloud("Finding a Confluence page or folder", Gap::V1Form)?;
        if !is_not_found(not_a_page) {
            return Ok(None);
        }
        let mut unread = Vec::new();
        for (content_type, collection) in TREE_COLLECTIONS {
            if content_type == PAGE_CONTENT_TYPE {
                continue;
            }
            let found = match self
                .read_container(content_type, collection, content_id)
                .await
            {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(refusal) if is_scope_mismatch(&refusal) => {
                    unread.push(UnreadContainer {
                        content_type,
                        collection,
                        refusal,
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            // A trashed or archived container is not downloaded.
            if !is_current(found.status.as_deref()) {
                return Ok(None);
            }
            return Ok(Some(ChildPage {
                id: found.id,
                content_type: content_type.to_string(),
                title: found.title,
                status: found.status.unwrap_or_default(),
                parent_id: found.parent_id,
                space_key: None,
            }));
        }
        self.check_unread_containers(content_id, unread, not_a_page)
            .await?;
        Ok(None)
    }

    /// Reads `content_id` as `content_type` content through its v2
    /// `collection`, or `None` when there is no such content.
    async fn read_container(
        &self,
        content_type: &str,
        collection: &str,
        content_id: &str,
    ) -> Result<Option<ConfluenceChildEntry>> {
        let url = self.container_url(collection, content_id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {content_type}"))?;
        let response = match AtlassianClient::ensure_success(response).await {
            Err(error) if is_not_found(&error) => return Ok(None),
            response => response?,
        };
        response
            .json()
            .await
            .map(Some)
            .with_context(|| format!("Failed to parse the {content_type} response"))
    }

    /// Fails when `content_id`, which no type that could be read has, is or
    /// may be one of the `unread` types: see [`Self::find_container`].
    async fn check_unread_containers(
        &self,
        content_id: &str,
        mut unread: Vec<UnreadContainer>,
        not_a_page: &anyhow::Error,
    ) -> Result<()> {
        if unread.is_empty() {
            return Ok(());
        }
        let (content_type, status) = match self
            .content_type_and_status(content_id, BLOG_READS)
            .await
        {
            Ok(content) => content,
            // Not found, not to be read, or no longer served: it does not
            // say.
            Err(error) if is_refusal(&error) || is_gone(&error) => (None, None),
            Err(error) => {
                return Err(error.context(format!("Failed to tell what content {content_id} is")))
            }
        };
        if let Some(content_type) = content_type.as_deref() {
            let Some(at) = unread
                .iter()
                .position(|unread| unread.content_type == content_type)
            else {
                return Ok(());
            };
            if !is_current(status.as_deref()) {
                return Ok(());
            }
            let what =
                OtherContent::from_type(content_type).map_or("content", OtherContent::described);
            return Err(unread.swap_remove(at).refusal.context(format!(
                "{content_id} is {what}, which this OAuth login could not read"
            )));
        }
        // What it is could not be told. A type with no known scope, as a slide
        // is, leaves nothing to add.
        let mut types = Vec::new();
        let mut scopes = Vec::new();
        let mut refused_with_its_scopes = None;
        for (at, unread) in unread.iter().enumerate() {
            let path = format!("/wiki/api/v2/{}/{{id}}", unread.collection);
            let needed = oauth_scopes::scopes_of("GET", &path);
            let Some(what) =
                OtherContent::from_type(unread.content_type).filter(|_| !needed.is_empty())
            else {
                continue;
            };
            let missing = oauth_scopes::missing(needed, self.client.oauth_granted());
            if missing.is_empty() {
                refused_with_its_scopes.get_or_insert((at, what));
            } else {
                types.push(what.described().to_string());
                scopes.extend(missing.iter().map(|scope| format!("`{scope}`")));
            }
        }
        if !scopes.is_empty() {
            return Err(AtlassianError::OAuthScopeMismatch(format!(
                "No page {content_id} was found, and whether it is {} could not be told: \
                 Atlassian refused this OAuth login those reads, which need {}. Add the scopes \
                 to the app under Permissions in the Atlassian developer console, then run \
                 `jiraiya login --scope` naming them with every other scope wanted (see \
                 docs/oauth.md). The read of the page said: {not_a_page:#}",
                sentence_list(&types, "or"),
                sentence_list(&scopes, "and"),
            ))
            .into());
        }
        // A login that has the scope is not told to add it: the refusal says
        // what is left to try.
        match refused_with_its_scopes {
            Some((at, what)) => Err(unread.swap_remove(at).refusal.context(format!(
                "Whether {content_id} is {} could not be told",
                what.described()
            ))),
            None => Ok(()),
        }
    }

    /// Lists the top of a space's content tree: the pages with no parent, and
    /// the folders, whiteboards, databases and embeds with none.
    pub async fn get_space_roots(&self, space_key: &str) -> Result<Vec<ChildPage>> {
        if self.client.is_confluence_server_dc() {
            return self.v1_space_roots(space_key).await;
        }
        let space_id = self.resolve_space_id(space_key).await?;
        let mut roots = self.get_space_root_pages(&space_id).await?;
        roots.extend(self.get_space_root_containers(space_key).await?);
        Ok(roots)
    }

    /// Fetches top-level pages in a space (pages with no parent), handling pagination.
    ///
    /// Uses the v2 API endpoint `/wiki/api/v2/spaces/{space-id}/pages?depth=root`.
    pub async fn get_space_root_pages(&self, space_id: &str) -> Result<Vec<ChildPage>> {
        self.require_cloud(
            "Listing the top-level pages of a Confluence space",
            Gap::V1Form,
        )?;
        let url = format!(
            "{}/wiki/api/v2/spaces/{}/pages?depth=root&limit=50",
            self.client.instance_url(),
            path_segment("space ID", space_id)?
        );
        let pages: Vec<ConfluenceSpacePageEntry> =
            self.drain_listing(url, "space root pages").await?;

        Ok(pages
            .into_iter()
            .map(|entry| ChildPage {
                id: entry.id,
                content_type: PAGE_CONTENT_TYPE.to_string(),
                title: entry.title,
                status: entry.status.unwrap_or_default(),
                parent_id: entry.parent_id,
                space_key: None,
            })
            .collect())
    }

    /// Finds the content other than pages that sits at the top of a space. The
    /// v2 API lists only root *pages*, so this searches by type and keeps what
    /// has no ancestors.
    async fn get_space_root_containers(&self, space_key: &str) -> Result<Vec<ChildPage>> {
        let cql = format!(
            "space={} and type in (folder,whiteboard,database,embed)",
            cql_literal(space_key)
        );
        let url = format!(
            "{}/wiki/rest/api/content/search?cql={}&expand=ancestors&limit=100",
            self.client.instance_url(),
            query_value(&cql)
        );
        let found: Vec<ConfluenceContainerEntry> =
            self.drain_listing(url, "space root folders").await?;

        Ok(found
            .into_iter()
            .filter(|entry| entry.ancestors.as_ref().is_some_and(Vec::is_empty))
            .filter(|entry| is_current(entry.status.as_deref()))
            .map(|entry| ChildPage {
                id: entry.id,
                content_type: entry.content_type,
                title: entry.title,
                status: entry.status.unwrap_or_default(),
                parent_id: None,
                space_key: None,
            })
            .collect())
    }

    /// Fetches every response of a listing, following `_links.next` until there
    /// is none. A response may be empty and still link onwards.
    async fn drain_listing<T: serde::de::DeserializeOwned>(
        &self,
        mut url: String,
        what: &str,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        let mut visited = HashSet::new();
        loop {
            let response = self
                .client
                .get_json(&url)
                .await
                .with_context(|| format!("Failed to fetch {what}"))?;
            let listing: ConfluenceListing<T> = AtlassianClient::ensure_success(response)
                .await?
                .json()
                .await
                .with_context(|| format!("Failed to parse the {what} response"))?;

            all.extend(listing.results);
            let Some(next) = listing.links.and_then(|l| l.next) else {
                return Ok(all);
            };
            url = self.client.confluence_rest_next_url(&next);
            if !visited.insert(url.clone()) {
                anyhow::bail!("Incomplete listing of {what}: Confluence repeated a next-page link");
            }
        }
    }

    /// Lists footer comments on a Confluence page, handling pagination.
    pub async fn get_page_comments(&self, page_id: &str) -> Result<Vec<ConfluenceComment>> {
        self.get_comments_of(ConfluenceContentType::Page, page_id, CommentKind::Footer)
            .await
    }

    /// Lists inline comments on a Confluence page, handling pagination.
    pub async fn get_page_inline_comments(&self, page_id: &str) -> Result<Vec<ConfluenceComment>> {
        self.get_comments_of(ConfluenceContentType::Page, page_id, CommentKind::Inline)
            .await
    }

    /// Lists the footer or inline comments on a page or blog post, handling
    /// pagination.
    pub async fn get_comments_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        kind: CommentKind,
    ) -> Result<Vec<ConfluenceComment>> {
        self.require_cloud("Listing Confluence comments", Gap::RichText)?;
        let url = format!(
            "{}/{}?body-format=atlas_doc_format",
            self.content_v2_url(content_type, id)?,
            kind.endpoint_segment()
        );
        self.fetch_comments_paginated(url, kind).await
    }

    /// Lists the direct replies (child comments) of a comment.
    ///
    /// `kind` selects which Confluence v2 endpoint to hit: footer replies and
    /// inline replies live on separate URLs. The returned comments are stamped
    /// with the same `kind` as the parent — Confluence treats reply chains as
    /// homogenous — and with `comment_id` as their parent.
    pub async fn get_comment_replies(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<Vec<ConfluenceComment>> {
        self.require_cloud("Listing the replies to a Confluence comment", Gap::RichText)?;
        let url = format!(
            "{}/children?body-format=atlas_doc_format",
            self.comment_url(comment_id, kind)?
        );
        let mut replies = self.fetch_comments_paginated(url, kind).await?;
        for reply in &mut replies {
            reply.parent_comment_id = Some(comment_id.to_string());
        }
        Ok(replies)
    }

    /// Lists the replies of a comment at every depth, up to `max_depth`
    /// levels (0 for all of them), and at most `limit` replies (0 for all).
    ///
    /// Confluence nests a footer reply to a reply under that reply, and the
    /// `children` endpoint lists direct replies only, so a footer thread is
    /// walked: each reply is followed by its own replies (depth-first, in
    /// order), and carries the comment it answers as its parent. Reading a
    /// reply's replies costs a request, so the walk stops once it has `limit`
    /// replies. An inline reply is always attached to the thread's first
    /// comment, so an inline thread is one listing.
    ///
    /// A comment of the other kind, or none, is an error rather than a thread
    /// with no replies. A reply deleted while the thread is read does not fail
    /// the walk, and is warned of: it stays as it was listed, with no replies
    /// of its own, or is left out if it was edited and its first version could
    /// no longer be read.
    ///
    /// Returns the replies and whether there are more than `limit`.
    pub async fn get_comment_reply_tree(
        &self,
        comment_id: &str,
        kind: CommentKind,
        max_depth: u32,
        limit: usize,
    ) -> Result<(Vec<ConfluenceComment>, bool)> {
        let walk =
            |depth: u32| kind == CommentKind::Footer && (max_depth == 0 || depth < max_depth);
        let thread = self.comment_url(comment_id, kind)?;
        let replies = match self.get_comment_replies(comment_id, kind).await {
            Ok(replies) if !replies.is_empty() => replies,
            listed => self.check_no_replies(comment_id, kind, listed).await?,
        };
        // A malformed listing that repeats a comment must not list it twice,
        // nor loop.
        let mut visited = HashSet::from([comment_id.to_string()]);
        // A stack of (reply, depth), popped in listing order.
        let mut pending: Vec<(ConfluenceComment, u32)> =
            replies.into_iter().rev().map(|reply| (reply, 1)).collect();
        let mut all = Vec::new();
        while let Some((reply, depth)) = pending.pop() {
            if !visited.insert(reply.id.clone()) {
                continue;
            }
            if limit > 0 && all.len() == limit {
                return Ok((all, true));
            }
            let id = reply.id.clone();
            all.push(reply);
            if walk(depth) {
                let nested = match self.get_comment_replies(&id, kind).await {
                    Ok(nested) => nested,
                    // A reply deleted while the thread is read has no replies.
                    Err(err) if self.deleted_since_listed(&err, &id, kind, &thread).await => {
                        warnings::report(format!(
                            "comment {id} was deleted while the thread was read, so any replies \
                             to it are not listed"
                        ));
                        Vec::new()
                    }
                    Err(err) => return Err(err),
                };
                pending.extend(nested.into_iter().rev().map(|r| (r, depth + 1)));
            }
        }
        Ok((all, false))
    }

    /// Shared paginated GET for the comments and replies endpoints.
    ///
    /// An edited comment deleted before its first version is read is left
    /// out, with a warning.
    async fn fetch_comments_paginated(
        &self,
        url: String,
        kind: CommentKind,
    ) -> Result<Vec<ConfluenceComment>> {
        let entries: Vec<ConfluenceCommentEntry> = self
            .drain_listing(url.clone(), "Confluence comments")
            .await?;

        let mut all_comments = Vec::with_capacity(entries.len());
        for c in entries {
            let body_adf = c.body.and_then(|b| {
                b.atlas_doc_format
                    .and_then(|a| serde_json::from_str(&a.value).ok())
            });
            // A listing describes the latest version of a comment, so who wrote
            // an edited comment, and when, is on its first version.
            let latest = c.version.unwrap_or_default();
            let version = latest.number;
            let (first, last_change) = if version.is_some_and(|number| number > 1) {
                match self.get_first_comment_version(&c.id, kind).await {
                    Ok(first) => (first, Some(latest)),
                    // Who wrote a deleted comment, and when, cannot be read.
                    Err(err) if self.deleted_since_listed(&err, &c.id, kind, &url).await => {
                        warnings::report(format!(
                            "comment {} was deleted while the comments were read, so it is left out",
                            c.id
                        ));
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                (latest, None)
            };
            let (updated, updated_by) = match last_change {
                Some(change) => (change.created_at, change.author_id),
                None => (None, None),
            };
            let (inline_marker_ref, inline_original_selection) = match c.properties {
                Some(p) => (
                    // Cloud sends an empty marker for a comment anchored to
                    // no text, such as a reply left behind when the first
                    // comment of its thread is deleted. Taken as a marker, it
                    // would match every mark with an empty ID.
                    p.inline_marker_ref.filter(|marker| !marker.is_empty()),
                    p.inline_original_selection,
                ),
                None => (None, None),
            };
            all_comments.push(ConfluenceComment {
                id: c.id,
                author: first.author_id.unwrap_or_default(),
                kind,
                body_adf,
                created: first.created_at.unwrap_or_default(),
                version,
                updated,
                updated_by,
                resolution_status: c.resolution_status,
                inline_marker_ref,
                inline_original_selection,
                parent_comment_id: None,
            });
        }

        Ok(all_comments)
    }

    /// Reads who first wrote a comment, and when.
    async fn get_first_comment_version(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<ConfluenceCommentVersion> {
        let url = format!("{}/versions/1", self.comment_url(comment_id, kind)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the first version of a Confluence comment")?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence comment version",
        )
        .await
    }

    /// Adds a footer comment to a Confluence page and returns the new
    /// comment's ID, `None` if Confluence's response does not name it.
    pub async fn add_page_comment(
        &self,
        page_id: &str,
        body_adf: &ValidatedAdfDocument,
    ) -> Result<Option<String>> {
        self.add_comment_to(ConfluenceContentType::Page, page_id, body_adf)
            .await
    }

    /// [`Self::add_page_comment`] for a page or blog post: the request names
    /// it as `pageId` or `blogPostId`.
    pub async fn add_comment_to(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        body_adf: &ValidatedAdfDocument,
    ) -> Result<Option<String>> {
        self.require_cloud("Adding a Confluence comment", Gap::RichText)?;
        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;

        let request = ConfluenceAddCommentRequest {
            container: CommentContainer::new(content_type, id),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            },
        };

        let url = format!("{}/wiki/api/v2/footer-comments", self.client.instance_url());

        let create = new_comment_create(content_type, id, CommentKind::Footer);
        let response = self
            .client
            .post_json(&url, &request)
            .await
            .map_err(|error| {
                create.send_failed(
                    error.context(format!("Failed to add Confluence {content_type} comment")),
                )
            })?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence add_page_comment non-success");
            return Err(create.answered(status, confluence_write_error(status, body, body_adf)));
        }

        Ok(created_comment_id_if_named(response).await)
    }

    /// Adds an inline comment anchored to a text selection on a Confluence
    /// page and returns the new comment's ID, `None` if Confluence's response
    /// does not name it.
    ///
    /// `anchor` is typically produced by [`Self::resolve_anchor`], which counts
    /// occurrences on the live page and validates that a 1-based `match_index`
    /// the user supplied is in range.
    pub async fn add_inline_page_comment(
        &self,
        page_id: &str,
        body_adf: &ValidatedAdfDocument,
        anchor: &InlineAnchor,
    ) -> Result<Option<String>> {
        self.add_inline_comment_to(ConfluenceContentType::Page, page_id, body_adf, anchor)
            .await
    }

    /// [`Self::add_inline_page_comment`] for a page or blog post: the request
    /// names it as `pageId` or `blogPostId`.
    pub async fn add_inline_comment_to(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        body_adf: &ValidatedAdfDocument,
        anchor: &InlineAnchor,
    ) -> Result<Option<String>> {
        self.require_cloud("Adding an inline Confluence comment", Gap::RichText)?;
        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;

        let request = ConfluenceAddInlineCommentRequest {
            container: CommentContainer::new(content_type, id),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            },
            inline_comment_properties: InlineCommentProperties {
                text_selection: anchor.text.clone(),
                text_selection_match_count: anchor.match_count,
                text_selection_match_index: anchor.match_index,
            },
        };

        let url = format!("{}/wiki/api/v2/inline-comments", self.client.instance_url());

        let create = new_comment_create(content_type, id, CommentKind::Inline);
        let response = self
            .client
            .post_json(&url, &request)
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to add Confluence inline comment"))
            })?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence add_inline_page_comment non-success");
            return Err(create.answered(status, confluence_write_error(status, body, body_adf)));
        }

        Ok(created_comment_id_if_named(response).await)
    }

    /// Replies to a footer or inline comment.
    ///
    /// `POST /wiki/api/v2/{segment}` with `parentCommentId` instead of a page
    /// ID. The parent is read first on `kind`'s endpoint: Confluence accepts a
    /// reply posted to the other kind's endpoint and files it in the parent's
    /// thread anyway, so without the check a wrong `kind` would be reported as
    /// the wrong kind of reply.
    ///
    /// Confluence nests a footer reply under the reply it answers, but
    /// attaches an inline reply to a reply to the thread's first comment. The
    /// POST response, and a read of the new comment made straight after it,
    /// can both name the thread's first comment as the parent either way, so
    /// neither is used: the parent is the comment named for a footer reply and
    /// that comment's own parent, if it has one, for an inline reply. A reply
    /// leaves a resolved inline thread resolved; the returned [`CommentReply`]
    /// carries the target's resolution status so the caller can say so. Its
    /// ID is `None` when Confluence's response does not name the new comment:
    /// the reply was posted, so that must not read as a failure to retry.
    pub async fn add_comment_reply(
        &self,
        parent_id: &str,
        kind: CommentKind,
        body_adf: &ValidatedAdfDocument,
    ) -> Result<CommentReply> {
        self.require_cloud("Replying to a Confluence comment", Gap::RichText)?;
        let parent = match self.get_comment_detail(parent_id, kind).await {
            Err(err) if is_not_found(&err) => {
                return Err(self
                    .comment_not_of_kind(err, parent_id, kind, "posted")
                    .await)
            }
            read => read?,
        };
        // Only the comment that starts an inline thread carries its
        // resolution status, and an inline reply to a reply joins that thread.
        // A footer comment cannot be resolved, so any status it carries is
        // not one `reopen` can act on. The status only adds a note to the
        // output, so a failed read of the thread's first comment leaves it
        // unknown rather than stopping the reply.
        let (thread_resolution_status, thread_status_unknown) =
            match (kind, &parent.parent_comment_id) {
                (CommentKind::Footer, _) => (None, false),
                (CommentKind::Inline, None) => (parent.resolution_status.clone(), false),
                (CommentKind::Inline, Some(root)) => {
                    match self.get_comment_detail(root, kind).await {
                        Ok(thread) => (thread.resolution_status, false),
                        Err(err) => {
                            debug!(
                                error = %err,
                                "Could not read the first comment of an inline thread"
                            );
                            (None, true)
                        }
                    }
                }
            };

        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;
        let request = ConfluenceAddCommentReplyRequest {
            parent_comment_id: parent_id.to_string(),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            },
        };
        let url = format!(
            "{}/wiki/api/v2/{}",
            self.client.instance_url(),
            kind.endpoint_segment()
        );
        // An inline reply to a reply joins the thread of that reply's parent.
        let thread = match kind {
            CommentKind::Footer => parent_id,
            CommentKind::Inline => parent.parent_comment_id.as_deref().unwrap_or(parent_id),
        };
        let create = Create::new(
            format!("The reply to comment {parent_id} may have been added"),
            format!(
                "with `confluence comment replies {thread} --kind {kind} --limit 0` (MCP: \
                 `confluence_comment_replies` with `kind: {kind}` and `limit: 0`)"
            ),
        );
        let response = self
            .client
            .post_json(&url, &request)
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to add Confluence comment reply"))
            })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence add_comment_reply non-success");
            return Err(create.answered(status, confluence_write_error(status, body, body_adf)));
        }
        let id = created_comment_id_if_named(response).await;

        let attached_to = match kind {
            CommentKind::Footer => None,
            CommentKind::Inline => parent.parent_comment_id,
        };
        Ok(CommentReply {
            id,
            kind,
            requested_parent_id: parent_id.to_string(),
            parent_id: attached_to.unwrap_or_else(|| parent_id.to_string()),
            thread_resolution_status,
            thread_status_unknown,
        })
    }

    /// Reads a comment on `kind`'s endpoint.
    ///
    /// `GET /wiki/api/v2/{segment}/{id}`.
    async fn get_comment_detail(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<ConfluenceCommentDetail> {
        let response = self
            .client
            .get_json(&self.comment_url(comment_id, kind)?)
            .await?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence comment detail",
        )
        .await
    }

    /// Reads a single comment's current `version.number`, and the ID of the
    /// comment it replies to, if any.
    ///
    /// `GET /wiki/api/v2/{segment}/{id}`. Used by
    /// [`Self::update_page_comment`] and
    /// [`Self::set_inline_comment_resolved`], which both need the version to
    /// bump.
    async fn get_comment_version_and_parent(
        &self,
        comment_id: &str,
        kind: CommentKind,
    ) -> Result<(u32, Option<String>)> {
        let response = self
            .client
            .get_json(&self.comment_url(comment_id, kind)?)
            .await
            .context("Failed to fetch Confluence comment")?;

        let detail: ConfluenceCommentDetail = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence comment detail",
        )
        .await?;

        let version = detail.version.and_then(|v| v.number).ok_or_else(|| {
            anyhow::anyhow!("Confluence comment {comment_id} response is missing version.number")
        })?;

        Ok((version, detail.parent_comment_id))
    }

    /// Edits an existing footer or inline comment's body.
    ///
    /// `PUT /wiki/api/v2/{segment}/{id}`. Confluence versions comments, so the
    /// current version is fetched first and the update sends `version.number +
    /// 1` alongside the new ADF body.
    ///
    /// `expected_version` is the version the new body was written from. The edit
    /// fails if the comment has changed since; without it, whatever the comment
    /// now says is replaced.
    pub async fn update_page_comment(
        &self,
        comment_id: &str,
        kind: CommentKind,
        body_adf: &ValidatedAdfDocument,
        expected_version: Option<u32>,
    ) -> Result<()> {
        self.require_cloud("Editing a Confluence comment", Gap::RichText)?;
        let (version, _parent) = match self.get_comment_version_and_parent(comment_id, kind).await {
            Err(err) if is_not_found(&err) => {
                return Err(self
                    .comment_not_of_kind(err, comment_id, kind, "changed")
                    .await)
            }
            read => read?,
        };
        if let Some(expected) = expected_version.filter(|expected| *expected != version) {
            anyhow::bail!(
                "Version conflict: comment {comment_id} is at version {version}, not {expected}. \
                 List the comments again and reapply the change"
            );
        }

        let adf_json =
            serde_json::to_string(body_adf).context("Failed to serialize ADF document")?;

        let request = ConfluenceUpdateCommentRequest {
            version: ConfluenceUpdateVersion {
                number: version + 1,
                message: None,
            },
            body: Some(ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: adf_json,
            }),
            resolved: None,
        };

        let url = self.comment_url(comment_id, kind)?;

        let response = self
            .client
            .put_json(&url, &request)
            .await
            .context("Failed to update Confluence comment")?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            debug!(status, body = %body, "Confluence update_page_comment non-success");
            return Err(confluence_write_error(status, body, body_adf));
        }

        Ok(())
    }

    /// Deletes a footer or inline comment from a Confluence page.
    ///
    /// `DELETE /wiki/api/v2/{segment}/{id}`, once
    /// [`Self::comment_delete_target`] has read the comment: Cloud deletes it
    /// from either kind's endpoint (rust-works/jiraiya#574), and a comment
    /// does not go to the trash, so a wrong `kind` is refused here, and a
    /// comment with replies is deleted only as `on_replies` allows. Returns
    /// what was read. A cancelled call ([`interrupt::requested`]) does not
    /// delete the comment it read, and fails with [`Cancelled`]
    /// (rust-works/jiraiya#661).
    pub async fn delete_page_comment(
        &self,
        comment_id: &str,
        kind: CommentKind,
        on_replies: OnReplies,
    ) -> Result<CommentDeleteTarget> {
        self.delete_page_comment_as_asked(comment_id, kind, on_replies, None)
            .await
    }

    /// [`Self::delete_page_comment`] after a question about the comment, read
    /// then as `asked`: nothing is deleted when its body differs now
    /// (rust-works/jiraiya#728).
    pub async fn delete_page_comment_as_asked(
        &self,
        comment_id: &str,
        kind: CommentKind,
        on_replies: OnReplies,
        asked: Option<&CommentDeleteTarget>,
    ) -> Result<CommentDeleteTarget> {
        let read = self.read_comment_delete_target(comment_id, kind).await;
        let target = match asked {
            Some(_) => read.context(UNREAD_AFTER_ANSWER)?,
            None => read?,
        };
        target.refuse_replies(on_replies)?;
        if let Some(asked) = asked {
            asked.ensure_unchanged(&target)?;
        }
        let check = || -> Result<()> {
            if interrupt::requested() {
                return Err(Cancelled(format!(
                    "{NOTHING_SUBMITTED}: {} was not deleted",
                    capitalised(&target.name)
                ))
                .into());
            }
            Ok(())
        };
        check()?;
        if self.client.is_confluence_server_dc() {
            self.v1_delete_comment(comment_id).await?;
        } else {
            let url = self.comment_delete_url(comment_id, kind)?;
            let response = self.client.delete_checked(&url, check).await?;
            AtlassianClient::ensure_success(response).await?;
        }
        Ok(target)
    }

    /// The URL [`Self::delete_page_comment`] sends its `DELETE` to.
    pub(crate) fn comment_delete_url(&self, comment_id: &str, kind: CommentKind) -> Result<String> {
        if self.client.is_confluence_server_dc() {
            self.content_url(comment_id)
        } else {
            self.comment_url(comment_id, kind)
        }
    }

    /// Resolves (`resolved = true`) or reopens (`resolved = false`) an inline
    /// comment.
    ///
    /// `PUT /wiki/api/v2/inline-comments/{id}` carrying the next `version`,
    /// read first, and the `resolved` flag. No `body` is sent: Cloud then
    /// leaves the stored one as it is, whereas a body sent back as read would
    /// store media Confluence cannot find as `UNKNOWN_ATTACHMENT`
    /// (rust-works/jiraiya#580).
    /// This is for inline comments, and for the comment that starts a thread:
    /// Confluence accepts the flag on a reply and then ignores it, so a reply is
    /// refused.
    pub async fn set_inline_comment_resolved(
        &self,
        comment_id: &str,
        resolved: bool,
    ) -> Result<()> {
        self.require_cloud(
            "Resolving or reopening a Confluence inline comment",
            Gap::CloudOnly,
        )?;
        let done = if resolved { "resolved" } else { "reopened" };
        let read = self
            .get_comment_version_and_parent(comment_id, CommentKind::Inline)
            .await;
        let (version, parent) = match read {
            Err(err) if is_not_found(&err) => {
                return Err(self
                    .comment_not_inline(err, comment_id, &format!("can be {done}"))
                    .await)
            }
            read => read?,
        };
        if let Some(parent) = parent {
            anyhow::bail!(
                "Comment {comment_id} is a reply, and only the comment that starts a thread can \
                 be {done}. Use comment {parent}"
            );
        }

        let request = ConfluenceUpdateCommentRequest {
            version: ConfluenceUpdateVersion {
                number: version + 1,
                message: None,
            },
            body: None,
            resolved: Some(resolved),
        };

        let url = self.comment_url(comment_id, CommentKind::Inline)?;

        let response = self
            .client
            .put_json(&url, &request)
            .await
            .context("Failed to update Confluence inline comment resolution")?;

        AtlassianClient::ensure_success(response).await?;

        Ok(())
    }

    /// Resolves an inline-comment anchor by counting `anchor_text` occurrences
    /// in the live page body the way Confluence does: outside code blocks,
    /// across block boundaries with nothing between, and including matches that
    /// overlap.
    ///
    /// `match_index_1based` is what the user typed (1-based) and is `None` if
    /// they omitted the flag. The returned [`InlineAnchor`] is ready to hand to
    /// [`Self::add_inline_page_comment`].
    ///
    /// # Errors
    ///
    /// - The anchor text does not appear on the page, or only in a code block.
    /// - The text appears more than once and no `--match-index` was supplied.
    /// - The supplied `--match-index` is outside `1..=match_count`.
    pub async fn resolve_anchor(
        &self,
        page_id: &str,
        anchor_text: &str,
        match_index_1based: Option<usize>,
    ) -> Result<InlineAnchor> {
        self.resolve_anchor_in(
            ConfluenceContentType::Page,
            page_id,
            anchor_text,
            match_index_1based,
        )
        .await
    }

    /// [`Self::resolve_anchor`] on a page or blog post.
    pub async fn resolve_anchor_in(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        anchor_text: &str,
        match_index_1based: Option<usize>,
    ) -> Result<InlineAnchor> {
        self.require_cloud("Anchoring a Confluence inline comment", Gap::RichText)?;
        let content = self.get_content_of(content_type, id).await?;

        let adf: AdfDocument = match content.body_adf {
            Some(value) => serde_json::from_value(value).with_context(|| {
                format!("Failed to parse {content_type} ADF for anchor resolution")
            })?,
            None => AdfDocument::new(),
        };

        let match_count = count_occurrences(&selectable_text(&adf), anchor_text);
        if match_count == 0 && code_block_contains(&adf, anchor_text) {
            anyhow::bail!(
                "anchor text {anchor_text:?} appears only in a code block on {content_type} \
                 {id}; Confluence cannot attach an inline comment to code"
            );
        }
        resolve_anchor_indices(
            anchor_text,
            match_count,
            match_index_1based,
            content_type,
            id,
        )
    }

    /// Resolves a space ID to a space key via the Confluence API.
    ///
    /// A failed lookup is an error: the ID is not the key, and a page read with
    /// it as one could not be written back.
    async fn resolve_space_key(&self, space_id: &str) -> Result<String> {
        Ok(self.read_space_by_id(space_id).await?.key)
    }

    /// Reads space `space_id`: its key and its home page.
    async fn read_space_by_id(&self, space_id: &str) -> Result<ConfluenceSpaceResponse> {
        let url = format!(
            "{}/wiki/api/v2/spaces/{}",
            self.client.instance_url(),
            path_segment("space ID", space_id)?
        );

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence space")?;

        let space: ConfluenceSpaceResponse = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to look up the key of Confluence space {space_id}"))?
            .json()
            .await
            .context("Failed to parse Confluence space response")?;

        Ok(space)
    }

    /// Fetches all labels on a Confluence page, handling pagination.
    pub async fn get_labels(&self, page_id: &str) -> Result<Vec<ConfluenceLabel>> {
        self.get_labels_of(ConfluenceContentType::Page, page_id)
            .await
    }

    /// Fetches all labels on a page or blog post, handling pagination.
    ///
    /// Adding and removing labels need no such form: [`Self::add_labels`] and
    /// [`Self::remove_labels`] use the v1 content resource, which takes the
    /// ID of any content. [`Self::find_labels`] tells what the ID is first.
    pub async fn get_labels_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<Vec<ConfluenceLabel>> {
        if self.client.is_confluence_server_dc() {
            return self.v1_labels(id).await;
        }
        let url = format!("{}/labels", self.content_v2_url(content_type, id)?);
        let what = format!("{content_type} labels");
        let labels: Vec<ConfluenceLabelEntry> = self.drain_listing(url, &what).await?;

        Ok(labels
            .into_iter()
            .map(|entry| ConfluenceLabel {
                id: entry.id,
                name: entry.name,
                prefix: entry.prefix,
            })
            .collect())
    }

    /// The labels of content `id`, which a label command was given as `asked`
    /// content, with what it is.
    ///
    /// An ID given as a page's may be a blog post's, as the requests that add
    /// and remove labels take either: when no page has it, the blog post's
    /// labels are read. One given as a blog post's must be a blog post's. An
    /// ID that is anything else fails, saying what it is with `hint`'s advice
    /// ([`LABELS_CLI`], [`LABELS_MCP`]). A read for a removal gives `done`
    /// (`removed`), so that a missing ID's error says nothing was.
    pub async fn find_labels(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
        done: Option<&str>,
    ) -> Result<(ConfluenceContentType, Vec<ConfluenceLabel>)> {
        let missing = |error: anyhow::Error| match done {
            Some(done) => missing_target_of(error, &format!("{asked} {id}"), done),
            None => error,
        };
        if self.client.is_confluence_server_dc() {
            let found = self.v1_label_content_type(asked, id, hint).await?;
            let labels = self.v1_labels(id).await.map_err(missing)?;
            return Ok((found, labels));
        }
        let error = match self.get_labels_of(asked, id).await {
            Ok(labels) => return Ok((asked, labels)),
            Err(error) if !may_be_another_content_type(&error) => return Err(error),
            Err(error) => error,
        };
        let why = if asked.is_page() {
            let blog_post = ConfluenceContentType::BlogPost;
            match self.get_labels_of(blog_post, id).await {
                Ok(labels) => return Ok((blog_post, labels)),
                Err(other) if !may_be_another_content_type(&other) => return Err(other),
                Err(_) => self
                    .other_content_named(id, "page or blog post", hint)
                    .await
                    .map_or(OtherTarget::Unnamed, OtherTarget::Is),
            }
        } else {
            self.other_target(asked, id, hint).await
        };
        Err(match why {
            OtherTarget::Is(why) | OtherTarget::MayBe(why) => error.context(why),
            OtherTarget::Unnamed => missing(error),
        })
    }

    /// What content `id`, given to a label command as `asked` content, is on
    /// Server and Data Center, whose v1 calls take any content's ID: see
    /// [`Self::find_labels`].
    ///
    /// An ID v1 does not show, such as a draft's, is taken as `asked`, and
    /// left to the label request to answer.
    async fn v1_label_content_type(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<ConfluenceContentType> {
        let found = match self.read_v1_content(id).await {
            Ok(content) => content.content_type,
            Err(error) if is_not_found(&error) => return Ok(asked),
            Err(error) => return Err(error),
        };
        let page = ConfluenceContentType::Page;
        let blog_post = ConfluenceContentType::BlogPost;
        match found.as_deref() {
            None => Ok(asked),
            Some(found) if found == blog_post.as_str() => Ok(blog_post),
            Some(found) if found == page.as_str() && asked == page => Ok(page),
            Some(found) if found == page.as_str() => anyhow::bail!(
                "{id} is a {}, not a {}: {}",
                page.noun(),
                asked.noun(),
                hint.page
            ),
            Some(found) => anyhow::bail!(
                "Confluence content {id} is of type {found}, not a page or blog post: jiraiya \
                 labels only pages and blog posts"
            ),
        }
    }

    /// Adds labels to content `id`, which a label command was given as
    /// `asked` content, and returns what it is with the names added and the
    /// names it already had, as Confluence stores them. Every name is sent,
    /// so one removed after the read is put back.
    ///
    /// The names are checked as [`Self::add_labels`] checks them, before the
    /// ID is read. Content that is neither a page nor a blog post is refused,
    /// and so is a page's ID given as a blog post's (see
    /// [`Self::find_labels`]), with nothing added.
    pub async fn add_labels_to(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        labels: &[String],
        hint: ContentTypeHint,
    ) -> Result<(ConfluenceContentType, ContentLabelsAdded)> {
        check_labels_can_be_added(&label_names(labels)?)?;
        let (found, on) = self.find_labels(asked, id, hint, None).await?;
        let sent = self.add_labels(id, labels).await?;
        Ok((found, ContentLabelsAdded::of(sent, &on)))
    }

    /// Adds one or more labels to a Confluence page.
    ///
    /// A name Confluence would store as something else (one with a space or a
    /// comma) or would reject (one with a character it forbids, or longer than
    /// it allows) is refused before anything is sent, so a bad name in a later
    /// batch leaves none added. Returns the names added, as Confluence stores
    /// them.
    ///
    /// A cancelled call ([`interrupt::requested`]) sends no further batch, and
    /// fails with [`Cancelled`], naming the labels sent.
    pub async fn add_labels(&self, page_id: &str, labels: &[String]) -> Result<Vec<String>> {
        let url = format!("{}/label", self.content_url(page_id)?);
        let names = label_names(labels)?;
        check_labels_can_be_added(&names)?;

        // Confluence takes at most `LABELS_PER_REQUEST` labels in one request
        // (`labels.too.many.entries`), so more are sent in batches.
        let mut listed = Vec::new();
        for (batch, chunk) in names.chunks(LABELS_PER_REQUEST).enumerate() {
            if interrupt::requested() {
                if batch == 0 {
                    return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
                }
                let added = batch * LABELS_PER_REQUEST;
                return Err(Cancelled(format!(
                    "The request was cancelled, so jiraiya sent no further request: sent the \
                     first {added} of {} labels to content {page_id} ({}); the other {} were not \
                     sent",
                    names.len(),
                    names[..added].join(", "),
                    names.len() - added
                ))
                .into());
            }
            let body: Vec<ConfluenceAddLabelEntry> = chunk
                .iter()
                .map(|name| ConfluenceAddLabelEntry {
                    prefix: "global".to_string(),
                    name: name.clone(),
                })
                .collect();

            let sent = match self.client.post_json(&url, &body).await {
                Ok(response) => AtlassianClient::ensure_success(response).await,
                Err(error) => Err(error.context("Failed to add labels")),
            };
            let response = match sent {
                Ok(response) => response,
                Err(error) if batch == 0 => return Err(error),
                Err(error) => {
                    let added = batch * LABELS_PER_REQUEST;
                    return Err(error.context(format!(
                        "Failed to add labels after the first {added} were sent"
                    )));
                }
            };
            // The response lists the content's labels, but only the first of many.
            let page: ConfluenceAddLabelResponse = response.json().await.unwrap_or_default();
            listed.extend(page.results);
        }
        Ok(names
            .iter()
            .map(|name| {
                let wanted = name.to_lowercase();
                listed
                    .iter()
                    .find(|label| label.name.to_lowercase() == wanted)
                    .map_or(wanted, |label| label.name.clone())
            })
            .collect())
    }

    /// The URL [`Self::remove_label`] sends its `DELETE` to, with the name
    /// checked.
    pub(crate) fn label_removal_url(&self, page_id: &str, label_name: &str) -> Result<String> {
        check_label_name(label_name)?;
        Ok(format!(
            "{}/label?name={}",
            self.content_url(page_id)?,
            query_value(label_name)
        ))
    }

    /// Removes a label from a Confluence page.
    ///
    /// `DELETE /wiki/rest/api/content/{id}/label?name={label}` (`/rest/api/…` on
    /// Server and Data Center). The label is
    /// named in the query string because the path form of this endpoint cannot
    /// carry every label name.
    pub async fn remove_label(&self, page_id: &str, label_name: &str) -> Result<()> {
        let url = self.label_removal_url(page_id, label_name)?;

        let response = self.client.delete(&url).await?;

        AtlassianClient::ensure_success(response).await?;

        Ok(())
    }

    /// Removes labels from a Confluence page, one request each, and returns the
    /// names removed.
    ///
    /// Every name is checked before the first request, and every one is tried.
    /// If any fail, the error says which were removed and which were not. A
    /// cancelled call ([`interrupt::requested`]) tries no more, and fails with
    /// [`Cancelled`], which says that too.
    pub async fn remove_labels(&self, page_id: &str, labels: &[String]) -> Result<Vec<String>> {
        self.remove_labels_from(ConfluenceContentType::Page, page_id, labels)
            .await
    }

    /// [`Self::remove_labels`] for a page or blog post. The requests are the
    /// same for either; only the error names the content as one or the other.
    pub async fn remove_labels_from(
        &self,
        content_type: ConfluenceContentType,
        page_id: &str,
        labels: &[String],
    ) -> Result<Vec<String>> {
        let names = label_names(labels)?;
        let mut removed = Vec::new();
        let mut failed = Vec::new();
        for (index, name) in names.iter().enumerate() {
            if interrupt::requested() {
                let failures: Vec<String> = failed
                    .iter()
                    .map(|(name, error)| format!("{name}: {error:#}"))
                    .collect();
                return Err(Cancelled(format!(
                    "The request was cancelled, so jiraiya sent no further request: removed {} \
                     of {} label(s) from {content_type} {page_id}. Removed: {}. Not removed: {}. \
                     Not tried: {}",
                    removed.len(),
                    names.len(),
                    listed_or_none(&removed, ", "),
                    listed_or_none(&failures, "; "),
                    names[index..].join(", ")
                ))
                .into());
            }
            match self.remove_label(page_id, name).await {
                Ok(()) => removed.push(name.clone()),
                Err(error) => failed.push((name, error)),
            }
        }
        if failed.is_empty() {
            return Ok(removed);
        }
        // With one label there is nothing to tell apart.
        if names.len() == 1 {
            if let Some((_, error)) = failed.pop() {
                return Err(error);
            }
        }
        let removed_list = listed_or_none(&removed, ", ");
        let failures: Vec<String> = failed
            .iter()
            .map(|(name, error)| format!("{name}: {error:#}"))
            .collect();
        anyhow::bail!(
            "Removed {} of {} label(s) from {content_type} {page_id}. Removed: {removed_list}. \
             Not removed: {}",
            removed.len(),
            names.len(),
            failures.join("; ")
        )
    }

    /// Fetches lightweight metadata (id, title, current version) for a page.
    ///
    /// Cheaper than [`AtlassianApi::get_content`] because it skips the body
    /// and the space-key lookup.
    pub async fn get_page_metadata(&self, page_id: &str) -> Result<PageMetadata> {
        self.get_metadata_of(ConfluenceContentType::Page, page_id)
            .await
    }

    /// [`Self::get_page_metadata`] for a page or blog post.
    pub async fn get_metadata_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<PageMetadata> {
        if self.client.is_confluence_server_dc() {
            return self.v1_metadata(content_type, id).await;
        }
        let url = self.content_v2_url(content_type, id)?;

        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {content_type} metadata"))?;

        let page: ConfluencePageResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            content_type.parse_failure(),
        )
        .await?;

        Ok(PageMetadata {
            id: page.id,
            title: page.title,
            current_version: page.version.map(|v| v.number),
        })
    }

    /// [`Self::get_metadata_of`] and [`Self::list_versions_of`] together, as
    /// `history` shows them. On Server and Data Center the current version is
    /// read once for both.
    pub async fn get_history_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(PageMetadata, Vec<PageVersion>, bool)> {
        if self.client.is_confluence_server_dc() {
            return self.v1_history(content_type, id, since, limit).await;
        }
        let metadata = self.get_metadata_of(content_type, id).await?;
        let (versions, truncated) = self
            .list_versions_of(content_type, id, since, limit)
            .await?;
        Ok((metadata, versions, truncated))
    }

    /// Lists version history for a Confluence page, auto-paginated.
    ///
    /// Returns up to `limit` versions matching the optional `since` filter.
    /// `limit = 0` means unlimited. The Confluence v2 API returns versions
    /// newest-first, so encountering a version older than `since` ends
    /// pagination early.
    ///
    /// The boolean in the return tuple is `truncated`: `true` when `limit`
    /// was hit before the API was exhausted (more newer-than-`since`
    /// versions exist upstream).
    pub async fn list_page_versions(
        &self,
        page_id: &str,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(Vec<PageVersion>, bool)> {
        self.list_versions_of(ConfluenceContentType::Page, page_id, since, limit)
            .await
    }

    /// [`Self::list_page_versions`] for a page or blog post.
    pub async fn list_versions_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(Vec<PageVersion>, bool)> {
        if self.client.is_confluence_server_dc() {
            return self.v1_versions(content_type, id, since, limit).await;
        }
        // Page size: cap at 100 per the v2 API; otherwise size to `limit`.
        let page_size = if limit == 0 { 100 } else { limit.min(100) };
        let mut url = format!(
            "{}/versions?limit={}",
            self.content_v2_url(content_type, id)?,
            page_size
        );

        let mut collected: Vec<PageVersion> = Vec::new();
        let mut visited = HashSet::new();

        // A response may be empty and still link onwards.
        loop {
            let response =
                self.client.get_json(&url).await.with_context(|| {
                    format!("Failed to fetch Confluence {content_type} versions")
                })?;

            let resp: ConfluenceVersionsResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence versions response",
            )
            .await?;

            let page_count = resp.results.len();
            let next_link = resp.links.and_then(|l| l.next);

            for (idx, entry) in resp.results.into_iter().enumerate() {
                let version = PageVersion {
                    number: entry.number,
                    created_at: entry.created_at.unwrap_or_default(),
                    author_id: entry.author_id.unwrap_or_default(),
                    message: entry.message.unwrap_or_default(),
                    minor_edit: entry.minor_edit.unwrap_or(false),
                };

                if let Some(filter) = since {
                    if !filter.matches(&version) {
                        // Versions are newest-first; nothing further can match.
                        return Ok((collected, false));
                    }
                }

                collected.push(version);
                if limit > 0 && collected.len() as u32 >= limit {
                    // Truncated if more results exist on this page or in
                    // subsequent pages.
                    let more_on_page = idx + 1 < page_count;
                    let has_next = next_link.is_some();
                    return Ok((collected, more_on_page || has_next));
                }
            }

            let Some(next_path) = next_link else {
                return Ok((collected, false));
            };
            url = confluence_next_url(self.client.instance_url(), &next_path);
            if !visited.insert(url.clone()) {
                anyhow::bail!(
                    "Incomplete listing of {content_type} versions: Confluence repeated a \
                     next-page link"
                );
            }
        }
    }

    /// Uploads an attachment to a Confluence page or blog post from a local
    /// file path.
    ///
    /// The attachment is named `filename`, or after the local file. The call
    /// fails if the name cannot be stored as given, or if Confluence reports a
    /// different one.
    ///
    /// An upload only creates an attachment. Confluence matches names without
    /// regard to case, and answers an upload whose name differs only in case
    /// from an existing one by adding a new version to that attachment. So
    /// nothing is uploaded if the page already has the name in any case: a new
    /// version is [`Self::update_attachment`]'s to write.
    ///
    /// Confluence takes a file for published content unless it is told that
    /// the content is a draft, and answers 404 for one that has never been
    /// published. On Cloud, such a 404 is followed by a read of the content's
    /// status, and the file is sent again if that is `draft`. A read that
    /// fails other than with a 404 is reported along with the first answer.
    /// Server and Data Center, where an upload to a draft has not been tried,
    /// are sent the file once.
    ///
    /// Streams the file body — the file is never fully buffered in memory.
    /// Sends `X-Atlassian-Token: no-check` (Atlassian convention for
    /// state-changing multipart endpoints).
    pub async fn upload_attachment(
        &self,
        page_id: &str,
        file_path: &Path,
        filename: Option<&str>,
        comment: Option<&str>,
        minor_edit: bool,
    ) -> Result<ConfluenceAttachment> {
        // Attachment creation is v1-only: the v2 API has no
        // attachment-creation endpoint, and POSTing to
        // `/wiki/api/v2/pages/{id}/attachments` returns HTTP 405.
        let url = format!("{}/child/attachment", self.content_url(page_id)?);

        let requested = match filename {
            Some(name) => name.to_string(),
            None => local_file_name(file_path)?,
        };
        let name = storable_attachment_name(&requested)?;
        let form = || attachment_form(file_path, &name, comment, minor_edit);
        // Opened once before the check, so an unreadable file is reported
        // without a request.
        form().await?;
        self.ensure_attachment_name_unused(page_id, &name).await?;

        let headers = [("X-Atlassian-Token", "no-check")];
        let create = Create::new(
            format!("The attachment {name:?} may have been uploaded to content {page_id}"),
            format!(
                "with `confluence attachment list {page_id} --limit 0` (MCP: \
                 `confluence_attachment_list` with `limit: 0`)"
            ),
        );
        let response = self
            .client
            .post_multipart(&url, &form, &headers)
            .await
            .map_err(|error| create.send_failed(error))?;
        let stored = match AtlassianClient::ensure_created(response, &create).await {
            Err(refused) if is_not_found(&refused) && !self.client.is_confluence_server_dc() => {
                match self.content_type_and_status(page_id, DRAFT_READS).await {
                    // A 404 stored nothing, so the file can be sent again.
                    Ok((_, status)) if status.as_deref() == Some("draft") => {
                        let url = format!("{url}?status=draft");
                        let response = self
                            .client
                            .post_multipart(&url, &form, &headers)
                            .await
                            .map_err(|error| create.send_failed(error))?;
                        AtlassianClient::ensure_created(response, &create).await
                    }
                    Err(unread) if !is_not_found(&unread) => Err(refused.context(format!(
                        "Nothing was uploaded, and the file was not sent as one for a draft, \
                         as reading whether {page_id} is a draft failed: {unread:#}"
                    ))),
                    _ => Err(refused),
                }
            }
            answered => answered,
        }?;

        let resp: ConfluenceV1AttachmentResponse = AtlassianClient::parse_created(
            stored,
            "Failed to parse upload attachment response",
            &create,
        )
        .await?;

        let entry = resp.results.into_iter().next().ok_or_else(|| {
            create.response_unread(anyhow::anyhow!("Upload response contained no attachment"))
        })?;
        let attachment = ConfluenceAttachment::from(entry);
        check_stored_name(&attachment, &name)?;
        Ok(attachment)
    }

    /// Uploads a **new binary version** of an existing attachment, bumping its
    /// version rather than creating a second attachment.
    ///
    /// The attachment keeps its name unless `filename` renames it, and its
    /// comment, which Confluence shows as the description, unless `comment`
    /// replaces it (an empty one clears it).
    ///
    /// Targets the per-attachment `.../child/attachment/{attachmentId}/data`
    /// endpoint (v1 only, like attachment creation — the v2 API has no
    /// attachment-mutation endpoint). That endpoint accepts any page ID, and
    /// picks the attachment to write to partly by file name: if another one on
    /// the page has the new name, or the current one, the content can land on it
    /// while the response still describes `attachment_id`. So nothing is
    /// uploaded unless the attachment belongs to `page_id` and shares neither
    /// name.
    ///
    /// An attachment in the trash is refused too: Confluence leaves it there,
    /// adds the file as a new attachment, and answers with the trashed one as
    /// it was (rust-works/jiraiya#726). So that such an answer cannot pass for
    /// success when the attachment is trashed after it was read, Cloud
    /// answering with a version no higher than the one read is an error. That
    /// misses one given a version by someone else, and then trashed, in the
    /// same window. Server and Data Center, where this has not been tried, are
    /// not held to it.
    ///
    /// Returns the updated attachment metadata, after checking that it
    /// describes `attachment_id`.
    pub async fn update_attachment(
        &self,
        page_id: &str,
        attachment_id: &str,
        file_path: &Path,
        filename: Option<&str>,
        comment: Option<&str>,
        minor_edit: bool,
    ) -> Result<ConfluenceAttachment> {
        let url = format!(
            "{}/child/attachment/{}/data",
            self.content_url(page_id)?,
            path_segment("attachment ID", attachment_id)?
        );
        let new_name = filename.map(storable_attachment_name).transpose()?;

        let current = self.get_attachment_entry(attachment_id).await?;
        if current.status.as_deref() == Some("trashed") {
            anyhow::bail!(
                "Attachment {attachment_id} is in the trash, and Confluence would add the file \
                 as a new attachment instead of a version of it. Restore it from the trash first \
                 (with its page, if that is there too). A page that is not in the trash also \
                 takes the file as a new attachment, with `confluence attachment upload` (MCP: \
                 `confluence_attachment_upload`). Nothing was uploaded."
            );
        }
        let collection = match current.owner() {
            Some((collection, owner)) if owner == page_id => collection,
            Some((_, owner)) => anyhow::bail!(
                "Attachment {attachment_id} is not on page {page_id}: it belongs to {owner}. \
                 Nothing was uploaded."
            ),
            None => anyhow::bail!(
                "Cannot confirm that attachment {attachment_id} is on page {page_id}: \
                 Confluence did not say what it belongs to. Nothing was uploaded."
            ),
        };
        let name = new_name.unwrap_or_else(|| current.title.clone());
        // Confluence would clear the description of a version sent without one.
        let comment = comment.or_else(|| current.comment.as_deref().filter(|c| !c.is_empty()));
        self.ensure_attachment_names_free(
            collection,
            page_id,
            attachment_id,
            &current.title,
            &name,
        )
        .await?;

        let form = || attachment_form(file_path, &name, comment, minor_edit);
        let create = Create::new(
            format!(
                "A new version of attachment {attachment_id} on content {page_id} may have been \
                 uploaded"
            ),
            format!(
                "its version with `confluence attachment list {page_id} --limit 0 -o yaml` (MCP: \
                 `confluence_attachment_list` with `limit: 0`)"
            ),
        );
        let response = self
            .client
            .post_multipart(&url, form, &[("X-Atlassian-Token", "no-check")])
            .await
            .map_err(|error| create.send_failed(error))?;

        // The `.../data` endpoint returns the updated attachment as a bare
        // Content object (not the `{results: [...]}` envelope the create
        // endpoint returns).
        let entry: ConfluenceV1AttachmentEntry = AtlassianClient::parse_created(
            AtlassianClient::ensure_created(response, &create).await?,
            "Failed to parse update attachment response",
            &create,
        )
        .await?;
        let attachment = ConfluenceAttachment::from(entry);
        if attachment.id != attachment_id {
            anyhow::bail!(
                "Confluence wrote the new version to attachment {} instead of {attachment_id}. \
                 Check both on page {page_id}.",
                attachment.id
            );
        }
        if let (false, Some(read), Some(answered)) = (
            self.client.is_confluence_server_dc(),
            current.version.as_ref().map(|v| v.number),
            attachment.version,
        ) {
            if answered <= read {
                anyhow::bail!(
                    "Confluence did not give attachment {attachment_id} a new version: it \
                     answered with version {answered}, and version {read} was there before the \
                     upload. If the attachment was moved to the trash meanwhile, the file was \
                     added as a new attachment: check the attachments on page {page_id}."
                );
            }
        }
        check_stored_name(&attachment, &name)?;
        Ok(attachment)
    }

    /// Every current attachment of the content, listed through the v2
    /// `collection` that serves its type.
    async fn content_attachments(
        &self,
        collection: &str,
        content_id: &str,
    ) -> Result<Vec<ConfluenceAttachmentEntry>> {
        if self.client.is_confluence_server_dc() {
            return self.v1_attachments(content_id).await;
        }
        let url = format!(
            "{}/wiki/api/v2/{collection}/{}/attachments?limit=250",
            self.client.instance_url(),
            path_segment("page ID", content_id)?
        );
        self.drain_listing(url, "page attachments").await
    }

    /// [`Self::content_attachments`] for an ID that does not say what kind of
    /// content it is. Each collection answers 404 for an ID of another kind;
    /// when all of them do, the first answer is the error.
    async fn attachments_of_any_content(
        &self,
        content_id: &str,
    ) -> Result<Vec<ConfluenceAttachmentEntry>> {
        if self.client.is_confluence_server_dc() {
            return self.v1_attachments(content_id).await;
        }
        let [usual, others @ ..] = ATTACHMENT_COLLECTIONS;
        let not_found = match self.content_attachments(usual, content_id).await {
            Err(error) if is_not_found(&error) => error,
            listed => return listed,
        };
        for collection in others {
            match self.content_attachments(collection, content_id).await {
                Err(error) if is_not_found(&error) => {}
                listed => return listed,
            }
        }
        Err(not_found)
    }

    /// Fails if an attachment on the content is already called `name`, in any
    /// case, or if that cannot be established.
    async fn ensure_attachment_name_unused(&self, content_id: &str, name: &str) -> Result<()> {
        let wanted = name.to_lowercase();
        let existing = self.attachments_of_any_content(content_id).await?;
        if let Some(other) = existing.iter().find(|a| a.title.to_lowercase() == wanted) {
            anyhow::bail!(
                "Attachment {} on page {content_id} is already named {:?}. Confluence matches \
                 names without regard to case and does not keep both: update attachment {} to \
                 give it a new version, or choose another filename. Nothing was uploaded.",
                other.id,
                other.title,
                other.id
            );
        }
        Ok(())
    }

    /// Fails if an attachment other than `attachment_id` on the same content is
    /// called `current_name` or `new_name`. Confluence matches names without
    /// regard to case.
    async fn ensure_attachment_names_free(
        &self,
        collection: &str,
        content_id: &str,
        attachment_id: &str,
        current_name: &str,
        new_name: &str,
    ) -> Result<()> {
        let current = current_name.to_lowercase();
        let wanted = new_name.to_lowercase();
        let existing = self.content_attachments(collection, content_id).await?;
        for other in existing.iter().filter(|a| a.id != attachment_id) {
            let title = other.title.to_lowercase();
            if title == current {
                anyhow::bail!(
                    "Cannot update attachment {attachment_id}: attachment {} on page \
                     {content_id} has the same name, {:?}, and Confluence could write onto \
                     it instead, even when renaming. Delete or rename one of the two in \
                     Confluence first. Nothing was uploaded.",
                    other.id,
                    other.title
                );
            }
            if title == wanted {
                anyhow::bail!(
                    "Cannot update attachment {attachment_id}: attachment {} on page \
                     {content_id} is already named {:?}, and Confluence could write onto it \
                     instead. Choose another filename. Nothing was uploaded.",
                    other.id,
                    other.title
                );
            }
        }
        Ok(())
    }

    /// Lists attachments on a Confluence page, blog post or custom content
    /// (one page of results at a time).
    ///
    /// Unlike other v2 list helpers in this module, one response of up to
    /// `limit` attachments is returned: pass
    /// [`ConfluenceAttachmentPage::next_cursor`] back as `cursor` to fetch the
    /// next one. A `limit` of 0 returns every attachment from `cursor` on.
    ///
    /// The ID does not say what kind of content it names, so the pages
    /// collection is asked first and the others when it answers 404.
    pub async fn list_attachments(
        &self,
        page_id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceAttachmentPage> {
        if self.client.is_confluence_server_dc() {
            return self.v1_list_attachments(page_id, cursor, limit).await;
        }
        let mut not_found = None;
        for collection in ATTACHMENT_COLLECTIONS {
            match self
                .list_attachments_in(collection, page_id, cursor, limit)
                .await
            {
                Err(error) if is_not_found(&error) => {
                    // The first error is the one about the page.
                    not_found.get_or_insert(error);
                }
                listed => return listed,
            }
        }
        Err(not_found.unwrap_or_else(|| anyhow::anyhow!("Content {page_id} not found")))
    }

    /// [`Self::list_attachments`] for content whose type is known, asking only
    /// its own collection.
    pub async fn list_attachments_of(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceAttachmentPage> {
        if self.client.is_confluence_server_dc() {
            return self.v1_list_attachments(id, cursor, limit).await;
        }
        self.list_attachments_in(content_type.collection(), id, cursor, limit)
            .await
    }

    /// [`Self::list_attachments`] in one v2 `collection`.
    async fn list_attachments_in(
        &self,
        collection: &str,
        page_id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceAttachmentPage> {
        let mut url = format!(
            "{}/wiki/api/v2/{collection}/{}/attachments?limit={}",
            self.client.instance_url(),
            path_segment("page ID", page_id)?,
            page_limit(limit)
        );
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(&query_value(c));
        }

        if limit == 0 {
            let entries: Vec<ConfluenceAttachmentEntry> =
                self.drain_listing(url, "page attachments").await?;
            return Ok(ConfluenceAttachmentPage {
                results: entries.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch page attachments")?;

        let resp: ConfluenceAttachmentsResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse attachments response",
        )
        .await?;

        let next_cursor = resp
            .links
            .and_then(|l| l.next)
            .and_then(|next_path| extract_cursor_from_next(&next_path));

        let results = resp.results.into_iter().map(Into::into).collect();

        Ok(ConfluenceAttachmentPage {
            results,
            next_cursor,
        })
    }

    /// Deletes an attachment by ID: moves it to the trash, or with `purge`
    /// deletes it permanently (requires space admin).
    ///
    /// It is read first, and deleted as its status allows: with `purge`, one
    /// not yet in the trash is moved there and then purged. One already there
    /// is refused without `purge`, with no `DELETE` sent. A failed purge after
    /// the move says the attachment was left in the trash. A cancelled call
    /// ([`interrupt::requested`]) sends no purge, and fails with
    /// [`Cancelled`]: neither the purge after a move (rust-works/jiraiya#625)
    /// nor that of one already in the trash (rust-works/jiraiya#661), also
    /// when the cancel arrives while an OAuth token is refreshed for it
    /// (rust-works/jiraiya#710).
    pub async fn delete_attachment(&self, attachment_id: &str, purge: bool) -> Result<()> {
        let removal = self.plan_attachment_removal(attachment_id, purge).await?;
        self.send_attachment_removal(attachment_id, removal).await
    }

    /// Reads attachment `attachment_id` and plans deleting it from its status
    /// ([`ContentRemoval::plan_attachment`]), without sending anything.
    pub(crate) async fn plan_attachment_removal(
        &self,
        attachment_id: &str,
        purge: bool,
    ) -> Result<ContentRemoval> {
        if self.client.is_confluence_server_dc() {
            return self.v1_plan_attachment_removal(attachment_id, purge).await;
        }
        let entry = self
            .get_attachment_entry(attachment_id)
            .await
            .map_err(|err| missing_target(err, &format!("attachment {attachment_id}")))?;
        ContentRemoval::plan_attachment(attachment_id, entry.status.as_deref(), purge)
    }

    /// Sends the `DELETE` requests of `removal`, planned by
    /// [`Self::plan_attachment_removal`], in order, reading nothing more: what
    /// was confirmed is what is sent.
    pub(crate) async fn send_attachment_removal(
        &self,
        attachment_id: &str,
        removal: ContentRemoval,
    ) -> Result<()> {
        if self.client.is_confluence_server_dc() {
            return self.v1_remove(attachment_id, "Attachment", removal).await;
        }
        let urls = self.attachment_removal_urls(attachment_id, removal)?;
        for (i, url) in urls.iter().enumerate() {
            let check =
                || ensure_removal_not_stopped(removal, i, "Attachment", attachment_id, None);
            check()?;
            let sent = self.send_delete(url, check).await;
            if i == 0 {
                sent?;
            } else {
                sent.with_context(|| {
                    format!("Attachment {attachment_id} was moved to the trash but not purged")
                })?;
            }
        }
        Ok(())
    }

    /// One `DELETE` of `url`, unless `check` fails just before it goes out,
    /// failing on any answer but success.
    async fn send_delete(
        &self,
        url: &str,
        check: impl Fn() -> Result<()> + Send + Sync,
    ) -> Result<()> {
        let response = self.client.delete_checked(url, check).await?;
        AtlassianClient::ensure_success(response).await.map(drop)
    }

    /// The URL of each `DELETE` that `removal` of attachment `attachment_id`
    /// sends, in order.
    fn attachment_removal_urls(
        &self,
        attachment_id: &str,
        removal: ContentRemoval,
    ) -> Result<Vec<String>> {
        let (url, queries) = if self.client.is_confluence_server_dc() {
            (
                self.content_url(attachment_id)?,
                server_dc::v1_queries(removal),
            )
        } else {
            (self.attachment_url(attachment_id)?, removal.queries())
        };
        Ok(queries
            .iter()
            .map(|query| match query {
                Some(query) => format!("{url}?{query}"),
                None => url.clone(),
            })
            .collect())
    }

    /// What [`Self::delete_attachment`] with `purge` does to attachment
    /// `attachment_id`, read in `status`, and the path of each `DELETE` it
    /// sends, in order, for a dry run. Fails as the delete does for one
    /// already in the trash without `purge`.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn attachment_removal(
        &self,
        attachment_id: &str,
        status: Option<&str>,
        purge: bool,
    ) -> Result<(ContentRemoval, Vec<String>)> {
        let removal = ContentRemoval::plan_attachment(attachment_id, status, purge)?;
        let paths = self
            .attachment_removal_urls(attachment_id, removal)?
            .iter()
            .map(|url| request_path(url))
            .collect();
        Ok((removal, paths))
    }

    /// Fetches metadata for a single attachment by ID (v2 API).
    ///
    /// Returns the same [`ConfluenceAttachment`] shape as
    /// [`ConfluenceApi::list_attachments`], including the `download_url`
    /// needed by [`ConfluenceApi::download_attachment_bytes`].
    pub async fn get_attachment(&self, attachment_id: &str) -> Result<ConfluenceAttachment> {
        Ok(self.get_attachment_entry(attachment_id).await?.into())
    }

    /// The v2 attachment record behind [`Self::get_attachment`].
    async fn get_attachment_entry(&self, attachment_id: &str) -> Result<ConfluenceAttachmentEntry> {
        if self.client.is_confluence_server_dc() {
            return self.v1_attachment(attachment_id).await;
        }
        let url = self.attachment_url(attachment_id)?;

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch attachment metadata")?;

        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse attachment response",
        )
        .await
    }

    /// Downloads the binary content of an attachment whose metadata is
    /// already in hand (e.g. from [`ConfluenceApi::list_attachments`]).
    ///
    /// The v1/v2 APIs report `download_url` as a path relative to the
    /// Confluence context root; it is resolved against the instance URL and
    /// fetched via the shared client, which follows the media-CDN redirect.
    ///
    /// Confluence takes the link for published content unless it is told that
    /// the content is a draft, and answers 404 for one that has never been
    /// published. On Cloud, such a 404 is followed by a read of the content's
    /// status, and the link is asked for again if that is `draft`. A read that
    /// fails other than with a 404 is reported along with the first answer.
    /// Server and Data Center, where this has not been tried, are asked once.
    pub async fn download_attachment_bytes(
        &self,
        attachment: &ConfluenceAttachment,
    ) -> Result<Vec<u8>> {
        let link = attachment.download_url.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "Attachment {} ({}) has no download URL",
                attachment.id,
                attachment.title
            )
        })?;
        let url = if self.client.is_confluence_server_dc() {
            rest_next_url(self.client.instance_url(), link)
        } else {
            resolve_attachment_download_url(self.client.instance_url(), link)
        };
        match self.client.get_bytes(&url).await {
            Err(refused) if is_not_found(&refused) && !self.client.is_confluence_server_dc() => {
                self.download_from_draft(attachment, &url, refused).await
            }
            answered => answered,
        }
    }

    /// Fetches an attachment's `url`, which was answered `refused` with a 404,
    /// as a draft's, if the content holding the attachment is one. Otherwise
    /// `refused` is the error.
    async fn download_from_draft(
        &self,
        attachment: &ConfluenceAttachment,
        url: &str,
        refused: anyhow::Error,
    ) -> Result<Vec<u8>> {
        let owner = async {
            if let Some(page_id) = &attachment.page_id {
                return Ok(Some(page_id.clone()));
            }
            // A blog post's attachment names its owner only in its own record.
            let entry = self.get_attachment_entry(&attachment.id).await?;
            anyhow::Ok(entry.owner().map(|(_, id)| id.to_string()))
        };
        let status = async {
            match owner.await? {
                Some(owner) => {
                    anyhow::Ok(self.content_type_and_status(&owner, DRAFT_READS).await?.1)
                }
                None => Ok(None),
            }
        };
        match status.await {
            Ok(Some(status)) if status == "draft" => {
                let separator = if url.contains('?') { '&' } else { '?' };
                self.client
                    .get_bytes(&format!("{url}{separator}status=draft"))
                    .await
            }
            Err(unread) if !is_not_found(&unread) => Err(refused.context(format!(
                "Attachment {} was not asked for as a draft's, as reading whether its content \
                 is a draft failed: {unread:#}",
                attachment.id
            ))),
            _ => Err(refused),
        }
    }

    /// Fetches an attachment's metadata by ID, then downloads its binary.
    ///
    /// Convenience for the single-attachment download path (CLI/MCP) where
    /// only the ID is known; the fan-out path uses
    /// [`ConfluenceApi::download_attachment_bytes`] directly to avoid an
    /// extra metadata round-trip per attachment.
    pub async fn download_attachment(
        &self,
        attachment_id: &str,
    ) -> Result<(ConfluenceAttachment, Vec<u8>)> {
        let attachment = self.get_attachment(attachment_id).await?;
        let bytes = self.download_attachment_bytes(&attachment).await?;
        Ok((attachment, bytes))
    }

    /// Fetches a Confluence page pinned to a specific version number.
    ///
    /// Like [`AtlassianApi::get_content`] but returns the historical
    /// snapshot at `version` rather than the current head. Used by the
    /// version-comparison tooling to fetch each side of the diff
    /// independently — Confluence stores versions as immutable snapshots.
    pub async fn get_page_at_version(&self, id: &str, version: u32) -> Result<ContentItem> {
        self.get_content_at_version(ConfluenceContentType::Page, id, version)
            .await
    }

    /// [`Self::get_page_at_version`] for a page or blog post.
    pub async fn get_content_at_version(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        version: u32,
    ) -> Result<ContentItem> {
        self.require_cloud(
            "Reading an earlier version of a Confluence page or blog post",
            Gap::RichText,
        )?;
        let url = format!(
            "{}?body-format=atlas_doc_format&version={}",
            self.content_v2_url(content_type, id)?,
            version
        );

        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch Confluence {content_type} version"))?;

        let page: ConfluencePageResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            content_type.parse_failure(),
        )
        .await?;

        debug!(
            id = page.id,
            version,
            title = page.title,
            content_type = content_type.as_str(),
            "Fetched Confluence content at specific version"
        );

        let body_adf = if let Some(body) = &page.body {
            if let Some(atlas_doc) = &body.atlas_doc_format {
                Some(
                    serde_json::from_str(&atlas_doc.value)
                        .context("Failed to parse ADF from Confluence body")?,
                )
            } else {
                None
            }
        } else {
            None
        };

        let space_key = self.resolve_space_key(&page.space_id).await?;
        let live_doc = page.is_live_doc();

        Ok(ContentItem {
            id: page.id,
            title: page.title,
            body_adf,
            metadata: ContentMetadata::Confluence {
                content_type,
                space_key,
                status: Some(page.status),
                version: page.version.map(|v| v.number),
                parent_id: page.parent_id,
                live_doc,
            },
        })
    }

    // ── Tasks ───────────────────────────────────────────────────────

    /// The v2 URL of a task, with the ID encoded as one path segment.
    fn task_url(&self, task_id: &str) -> Result<String> {
        Ok(format!(
            "{}/wiki/api/v2/tasks/{}",
            self.client.instance_url(),
            path_segment("task ID", task_id)?
        ))
    }

    /// The account ID of the authenticated user, from Confluence's
    /// current-user API (so it works on a site without Jira).
    pub async fn current_account_id(&self) -> Result<String> {
        self.require_cloud(
            "Naming the current Confluence user by account ID",
            Gap::AccountIds,
        )?;
        let identity = self.client.auth_identity(AuthService::Confluence).await?;
        identity
            .account_id
            .filter(|id| !id.trim().is_empty())
            .context("Confluence did not return an account ID for the authenticated user")
    }

    /// Turns a [`TaskQuery`] into the [`TaskFilter`] the API takes: parses the
    /// dates first, so a bad one fails before any request, then resolves `me`
    /// (once, however many filters use it) and the space key.
    pub async fn resolve_task_query(&self, query: &TaskQuery) -> Result<TaskFilter> {
        self.require_cloud("Listing Confluence tasks", Gap::CloudOnly)?;
        let bound = |raw: &Option<String>, end: BoundEnd, what: &str| -> Result<Option<i64>> {
            raw.as_deref()
                .map(|raw| date_bound_millis(raw, end).with_context(|| format!("Invalid {what}")))
                .transpose()
        };
        let due_from = bound(&query.due_from, BoundEnd::From, "due-from date")?;
        let due_to = bound(&query.due_to, BoundEnd::To, "due-to date")?;
        let created_from = bound(&query.created_from, BoundEnd::From, "created-from date")?;
        let created_to = bound(&query.created_to, BoundEnd::To, "created-to date")?;
        let completed_from = bound(&query.completed_from, BoundEnd::From, "completed-from date")?;
        let completed_to = bound(&query.completed_to, BoundEnd::To, "completed-to date")?;
        let assignee = nonblank(&query.assignee, "assignee")?;
        let created_by = nonblank(&query.created_by, "created-by account")?;
        let completed_by = nonblank(&query.completed_by, "completed-by account")?;
        let space = nonblank(&query.space, "space key")?;
        let page_id = nonblank(&query.page_id, "page ID")?;
        let blog_post_id = nonblank(&query.blog_post_id, "blog post ID")?;

        let people = [assignee, created_by, completed_by];
        let me = if people.iter().any(|who| who.is_some_and(is_me)) {
            Some(self.current_account_id().await?)
        } else {
            None
        };
        let person = |who: Option<&str>| -> Option<String> {
            who.map(|who| match &me {
                Some(me) if is_me(who) => me.clone(),
                _ => who.to_string(),
            })
        };

        let space_id = match space {
            Some(key) => Some(self.resolve_space_id(key).await?),
            None => None,
        };

        Ok(TaskFilter {
            status: query.status,
            assigned_to: person(assignee),
            created_by: person(created_by),
            completed_by: person(completed_by),
            space_id,
            page_id: page_id.map(str::to_string),
            blog_post_id: blog_post_id.map(str::to_string),
            due_from,
            due_to,
            created_from,
            created_to,
            completed_from,
            completed_to,
        })
    }

    /// Lists the tasks the user can view that match `filter` (one response
    /// at a time).
    ///
    /// One response of up to `limit` tasks is returned: pass
    /// [`TaskPage::next_cursor`] back as `cursor` to fetch the next one. A
    /// `limit` of 0 returns every task from `cursor` on.
    pub async fn list_tasks(
        &self,
        filter: &TaskFilter,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<TaskPage> {
        self.require_cloud("Listing Confluence tasks", Gap::CloudOnly)?;
        let mut url = format!(
            "{}/wiki/api/v2/tasks?body-format=atlas_doc_format&limit={}",
            self.client.instance_url(),
            page_limit(limit)
        );
        for (name, value) in filter.query_pairs() {
            url.push('&');
            url.push_str(name);
            url.push('=');
            url.push_str(&query_value(&value));
        }
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(&query_value(c));
        }

        if limit == 0 {
            let entries: Vec<ConfluenceTaskEntry> =
                self.drain_listing(url, "Confluence tasks").await?;
            return Ok(TaskPage {
                results: entries.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }

        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to list Confluence tasks")?;
        let resp: ConfluenceListing<ConfluenceTaskEntry> = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence tasks response",
        )
        .await?;

        let next_cursor = resp
            .links
            .and_then(|l| l.next)
            .and_then(|next_path| extract_cursor_from_next(&next_path));
        Ok(TaskPage {
            results: resp.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// Fetches one task by ID.
    pub async fn get_task(&self, task_id: &str) -> Result<ConfluenceTask> {
        self.require_cloud("Reading a Confluence task", Gap::CloudOnly)?;
        let url = format!("{}?body-format=atlas_doc_format", self.task_url(task_id)?);
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence task")?;
        let entry: ConfluenceTaskEntry = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence task response",
        )
        .await?;
        Ok(entry.into())
    }

    /// Sets a task's status unconditionally.
    ///
    /// Every update adds a version to the containing page, even one that
    /// leaves the status as it was; [`Self::set_task_status`] avoids that.
    pub async fn update_task_status(
        &self,
        task_id: &str,
        status: TaskStatus,
    ) -> Result<ConfluenceTask> {
        self.require_cloud("Completing or reopening a Confluence task", Gap::CloudOnly)?;
        let url = format!("{}?body-format=atlas_doc_format", self.task_url(task_id)?);
        let body = serde_json::json!({ "status": status.as_str() });
        let response = self
            .client
            .put_json(&url, &body)
            .await
            .context("Failed to update Confluence task")?;
        let entry: ConfluenceTaskEntry = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence task response",
        )
        .await?;
        Ok(entry.into())
    }

    /// Completes or reopens a task, sending the update only when the task's
    /// status differs, since each update adds a version to the containing
    /// page.
    ///
    /// The check and the update are separate requests, so `changed: false`
    /// describes the task as read: someone else may change it in between.
    pub async fn set_task_status(
        &self,
        task_id: &str,
        status: TaskStatus,
    ) -> Result<TaskStatusChange> {
        self.require_cloud("Completing or reopening a Confluence task", Gap::CloudOnly)?;
        let task = self.get_task(task_id).await?;
        if task.status.eq_ignore_ascii_case(status.as_str()) {
            return Ok(TaskStatusChange {
                task,
                changed: false,
            });
        }
        let task = self.update_task_status(task_id, status).await?;
        Ok(TaskStatusChange {
            task,
            changed: true,
        })
    }

    // ── Folders ─────────────────────────────────────────────────────

    /// `{instance}/wiki/api/v2/folders/{id}`, with the ID encoded as one path
    /// segment.
    fn folder_url(&self, folder_id: &str) -> Result<String> {
        Ok(format!(
            "{}{}/{}",
            self.client.instance_url(),
            NewFolder::PATH,
            path_segment("folder ID", folder_id)?
        ))
    }

    /// Makes every check a folder create makes before sending it, and returns
    /// the request: a title that is not blank and not over 255 characters
    /// (Confluence would name a folder with a blank title "Untitled folder"),
    /// the space, a title no other current folder of the space holds
    /// (ignoring case and surrounding space, as Confluence does), and the
    /// parent, which must be a current or draft page or folder of the space.
    /// The dry runs use it to reject the same input.
    pub async fn check_new_folder(
        &self,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
    ) -> Result<NewFolder> {
        self.require_cloud("Creating a Confluence folder", Gap::CloudOnly)?;
        if title.trim().is_empty() {
            anyhow::bail!(
                "Invalid folder title {title:?}: it must not be blank. Nothing was created."
            );
        }
        check_page_title(title).context("Nothing was created")?;
        if let Some(parent_id) = parent_id {
            path_segment("parent ID", parent_id)?;
        }
        let space = self.resolve_space(space_key).await?;
        // The key as Confluence spells it, not as it was typed.
        let space_key = if space.key.is_empty() {
            space_key.to_string()
        } else {
            space.key
        };
        if let Some(holder) = self.folder_title_holder(&space_key, title, None).await? {
            anyhow::bail!(
                "Folder title {title:?} {}. Choose another title. Nothing was created.",
                folder_held_by(&space_key, &holder)
            );
        }
        if let Some(parent_id) = parent_id {
            self.check_parent("folder", parent_id, &space_key, &space.id)
                .await?;
        }
        Ok(NewFolder {
            space_key,
            space_id: space.id,
            title: title.to_string(),
            parent_id: parent_id.map(String::from),
        })
    }

    /// Creates a folder checked by [`Self::check_new_folder`], and returns it
    /// as Confluence reports it. Without a parent, Confluence puts the folder
    /// under the space's home page.
    pub async fn create_folder(&self, folder: &NewFolder) -> Result<ConfluenceFolder> {
        self.require_cloud("Creating a Confluence folder", Gap::CloudOnly)?;
        let url = format!("{}{}", self.client.instance_url(), NewFolder::PATH);
        let create = new_folder_create(folder);
        let response = self
            .client
            .post_json(&url, &folder.body())
            .await
            .map_err(|error| {
                create.send_failed(error.context("Failed to send Confluence folder create request"))
            })?;
        let status = response.status().as_u16();
        let created: ConfluenceFolderResponse = AtlassianClient::parse_created(
            AtlassianClient::ensure_success(response)
                .await
                .with_context(|| {
                    format!(
                        "Failed to create folder {:?} in space {}",
                        folder.title, folder.space_key
                    )
                })
                .map_err(|error| create.answered(status, error))?,
            "Failed to parse Confluence folder response",
            &create,
        )
        .await?;
        let mut created = self.folder_from(created);
        created.space_key = Some(folder.space_key.clone());
        Ok(created)
    }

    /// Reads a folder: its title, status, space, parent and ancestors.
    ///
    /// A trashed folder has no place in the tree, so its ancestors are not
    /// read.
    pub async fn get_folder(&self, folder_id: &str) -> Result<ConfluenceFolder> {
        self.require_cloud("Reading a Confluence folder", Gap::CloudOnly)?;
        let mut folder = self.read_folder(folder_id).await?;
        if !folder.space_id.is_empty() {
            folder.space_key = Some(self.resolve_space_key(&folder.space_id).await?);
        }
        if folder.status == "current" {
            folder.ancestors = self.get_container_ancestors("folders", folder_id).await?;
        }
        Ok(folder)
    }

    /// Reads a folder without its space key or ancestors. A 404 says that the
    /// ID is not a folder's, which it is not when it is a page's.
    async fn read_folder(&self, folder_id: &str) -> Result<ConfluenceFolder> {
        let folder = self.read_folder_response(folder_id).await?;
        Ok(self.folder_from(folder))
    }

    /// [`Self::read_folder`], as Confluence returned the folder.
    async fn read_folder_response(&self, folder_id: &str) -> Result<ConfluenceFolderResponse> {
        match self.find_folder_response(folder_id).await? {
            Ok(folder) => Ok(folder),
            Err(body) => anyhow::bail!(
                "Folder {folder_id} not found, or you may not view it (HTTP 404). A page's ID \
                 is not a folder's: `confluence children` (MCP: `confluence_children`) gives \
                 the type of each item. Confluence response: {}",
                summarize_body(&body)
            ),
        }
    }

    /// Reads a folder as Confluence returns it, or, when it answers 404, the
    /// body of that answer.
    async fn find_folder_response(
        &self,
        folder_id: &str,
    ) -> Result<std::result::Result<ConfluenceFolderResponse, String>> {
        let url = self.folder_url(folder_id)?;
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence folder")?;
        if response.status().as_u16() == 404 {
            return Ok(Err(response.text().await.unwrap_or_default()));
        }
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse Confluence folder response",
        )
        .await
        .map(Ok)
    }

    /// A folder as Confluence returned it, with no space key or ancestors.
    fn folder_from(&self, folder: ConfluenceFolderResponse) -> ConfluenceFolder {
        let url = folder
            .links
            .and_then(|links| links.webui)
            .map(|webui| resolve_attachment_download_url(self.client.instance_url(), &webui));
        ConfluenceFolder {
            id: folder.id,
            title: folder.title,
            // A folder whose status is not known is not taken for a current
            // one, so it is not deleted.
            status: folder.status.unwrap_or_else(|| "unknown".to_string()),
            space_key: None,
            space_id: folder.space_id,
            parent_id: folder.parent_id,
            parent_type: folder.parent_type,
            ancestors: Vec::new(),
            url,
        }
    }

    /// The ancestors of a page, folder, whiteboard or other content served by
    /// v2 `collection`, from the top of the space down to its parent.
    ///
    /// The ancestors endpoint returns the nearest [`ANCESTOR_LIMIT`]; higher
    /// ones are read by asking again from the topmost one returned, through
    /// the collection of its own type. The list stops short of the top of the
    /// space when that cannot be done (see [`Self::walk_ancestors`]).
    async fn get_container_ancestors(
        &self,
        collection: &str,
        content_id: &str,
    ) -> Result<Vec<FolderAncestor>> {
        Ok(self.walk_ancestors(collection, content_id).await?.ancestors)
    }

    /// [`Self::get_container_ancestors`], saying whether the list reaches the
    /// top of the space.
    async fn walk_ancestors(&self, collection: &str, content_id: &str) -> Result<AncestorWalk> {
        let mut ancestors: Vec<FolderAncestor> = Vec::new();
        let mut from = self.container_url(collection, content_id)?;
        loop {
            let url = format!("{from}/ancestors?limit={ANCESTOR_LIMIT}");
            let response = self
                .client
                .get_json(&url)
                .await
                .context("Failed to fetch Confluence ancestors")?;
            let batch: ConfluenceAncestorsResponse = AtlassianClient::parse_json(
                AtlassianClient::ensure_success(response).await?,
                "Failed to parse Confluence ancestors response",
            )
            .await?;

            let full = batch.results.len() >= ANCESTOR_LIMIT;
            let mut higher: Vec<FolderAncestor> = batch
                .results
                .into_iter()
                .map(|ancestor| FolderAncestor {
                    id: ancestor.id,
                    content_type: ancestor
                        .content_type
                        .unwrap_or_else(|| PAGE_CONTENT_TYPE.to_string()),
                })
                .collect();
            let top = higher.first().cloned();
            higher.append(&mut ancestors);
            ancestors = higher;
            let Some(top) = top.filter(|_| full) else {
                return Ok(AncestorWalk {
                    ancestors,
                    reaches_top: true,
                });
            };
            let Some((_, collection)) = TREE_COLLECTIONS
                .iter()
                .find(|(known, _)| *known == top.content_type)
            else {
                return Ok(AncestorWalk {
                    ancestors,
                    reaches_top: false,
                });
            };
            let next = format!(
                "{}/wiki/api/v2/{collection}/{}",
                self.client.instance_url(),
                path_segment("ancestor ID", &top.id)?
            );
            if next == from {
                return Ok(AncestorWalk {
                    ancestors,
                    reaches_top: false,
                });
            }
            from = next;
        }
    }

    /// Reads folder `folder_id` for a delete, and fails unless it is current:
    /// only a current folder is moved to the trash. A trashed one is refused
    /// because jiraiya never purges a folder.
    pub async fn plan_folder_delete(&self, folder_id: &str) -> Result<ConfluenceFolder> {
        self.require_cloud("Deleting a Confluence folder", Gap::CloudOnly)?;
        let folder = self.read_folder(folder_id).await?;
        match folder.status.as_str() {
            "current" => Ok(folder),
            "trashed" => anyhow::bail!(
                "Folder {folder_id} ({}) is already in the trash. jiraiya does not purge \
                 folders: purge it from the space's trash in Confluence",
                folder.title
            ),
            other => anyhow::bail!(
                "Folder {folder_id} ({}) is {other}: only a current folder can be moved to the \
                 trash",
                folder.title
            ),
        }
    }

    /// Moves folder `folder_id` to the trash, and returns it as it was read
    /// just before. Its pages and folders are not deleted: Confluence moves
    /// them up to the folder's parent.
    ///
    /// The folder is read first, and anything but a current folder is refused
    /// (see [`Self::plan_folder_delete`]), so a folder already in the trash is
    /// never sent a second `DELETE`.
    pub async fn delete_folder(&self, folder_id: &str) -> Result<ConfluenceFolder> {
        self.require_cloud("Deleting a Confluence folder", Gap::CloudOnly)?;
        let folder = self.plan_folder_delete(folder_id).await?;
        let response = self
            .client
            .delete(&self.folder_url(folder_id)?)
            .await
            .context("Failed to send Confluence folder delete request")?;
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to delete folder {folder_id}"))?;
        Ok(folder)
    }

    /// Reads folder `folder_id` for a restore from the trash, and returns the
    /// request. Anything but a trashed folder is refused, and so is one whose
    /// title another current folder of its space has taken since: Confluence
    /// would restore it regardless, leaving two folders with one title, a
    /// state its create refuses to reach.
    ///
    /// The title is looked for by search, and then directly under the space's
    /// home page, where a folder too new for the search is seen
    /// (rust-works/jiraiya#699).
    pub async fn plan_folder_restore(&self, folder_id: &str) -> Result<FolderRestore> {
        self.require_cloud("Restoring a Confluence folder", Gap::CloudOnly)?;
        let response = self.read_folder_response(folder_id).await?;
        let version = response.version.as_ref().map_or(1, |v| v.number);
        let folder = self.folder_from(response);
        if folder.status != "trashed" {
            anyhow::bail!(
                "Folder {folder_id} ({}) is {}, not in the trash: only a trashed folder can be \
                 restored from it",
                folder.title,
                folder.status
            );
        }
        let space = self.read_space_by_id(&folder.space_id).await?;
        let space_key = space.key;
        let mut holder = self
            .folder_title_holder(&space_key, &folder.title, Some(folder_id))
            .await?;
        if let (None, Some(home)) = (&holder, &space.homepage_id) {
            holder = self
                .folder_title_holder_under(home, &folder.title, folder_id)
                .await?;
        }
        if let Some(holder) = holder {
            anyhow::bail!(
                "Folder {folder_id} was not restored from the trash: its title {:?} {}. \
                 Confluence would restore it regardless, leaving two folders with that title. \
                 Rename that folder in Confluence, or move it to the trash, first",
                folder.title,
                folder_held_by(&space_key, &holder)
            );
        }
        Ok(FolderRestore {
            folder,
            version: version.saturating_add(1),
        })
    }

    /// Restores folder `folder_id` from the trash, and returns it as it is
    /// afterwards. Confluence puts it under the space's home page, not under
    /// its former parent, and the pages and folders that moved up when it was
    /// deleted stay where they are.
    ///
    /// The folder is read first, and the restore is refused as
    /// [`Self::plan_folder_restore`] refuses it, so one restored meanwhile is
    /// not sent a second request.
    pub async fn restore_folder(&self, folder_id: &str) -> Result<ConfluenceFolder> {
        self.require_cloud("Restoring a Confluence folder", Gap::CloudOnly)?;
        let restore = self.plan_folder_restore(folder_id).await?;
        let response = self
            .client
            .put_json(&self.content_url(folder_id)?, &restore.body())
            .await
            .context("Failed to send Confluence folder restore request")?;
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to restore folder {folder_id} from the trash"))?;
        self.read_folder(folder_id).await.with_context(|| {
            format!("Folder {folder_id} was restored from the trash, but could not be read back")
        })
    }

    /// The current folder of space `space_key`, other than `except`, that
    /// holds `title`.
    ///
    /// Confluence keeps one title to a space among its current folders,
    /// comparing them without case and surrounding space; trashed folders
    /// hold none, and a page's title does not count. The v2 API cannot list
    /// folders by title, so this searches with CQL, whose title match ignores
    /// case, and compares the titles found again, so that a looser CQL match
    /// is not taken for a clash. A folder found is read once more before it
    /// is named, so one trashed, renamed or purged since the index last saw
    /// it holds nothing.
    ///
    /// The search index lags a folder created or restored in the last
    /// half-minute or so (15 to 25 seconds when tried), and the search misses
    /// it. A create then still meets Confluence's own refusal. A restore does
    /// not, so it also looks with [`Self::folder_title_holder_under`].
    async fn folder_title_holder(
        &self,
        space_key: &str,
        title: &str,
        except: Option<&str>,
    ) -> Result<Option<FolderTitleHolder>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let cql = format!(
            "type=folder and space={} and title={}",
            cql_literal(space_key),
            cql_literal(title)
        );
        let url = format!(
            "{}/wiki/rest/api/content/search?cql={}&limit=25",
            self.client.instance_url(),
            query_value(&cql)
        );
        let found: Vec<ConfluenceContainerEntry> =
            self.drain_listing(url, "folders with the title").await?;
        for entry in found {
            if Some(entry.id.as_str()) == except
                || !holds_folder_title(entry.status.as_deref(), &entry.title, title)
            {
                continue;
            }
            if self.folder_still_holds(&entry.id, title).await? {
                return Ok(Some(FolderTitleHolder {
                    id: entry.id,
                    title: entry.title,
                }));
            }
        }
        Ok(None)
    }

    /// The current folder directly under page `page_id`, other than `except`,
    /// that holds `title`, compared as [`Self::folder_title_holder`] compares.
    ///
    /// The listing does not come from the search index, so it shows a folder
    /// just created or restored. Under a space's home page are the folders
    /// created without a parent and those restored from the trash; one deeper
    /// in the space is not seen here. A listing that is refused (the page is
    /// not found or may not be viewed, or the token lacks the scope for it)
    /// names no holder, with a warning in the log: the search's answer
    /// stands.
    async fn folder_title_holder_under(
        &self,
        page_id: &str,
        title: &str,
        except: &str,
    ) -> Result<Option<FolderTitleHolder>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let children = match self.list_direct_children("pages", page_id).await {
            Err(error) if is_refusal(&error) => {
                tracing::warn!(
                    "The folders under page {page_id} were not listed, so a folder too new for \
                     the search could hold the title unseen: {error:#}"
                );
                return Ok(None);
            }
            children => children?,
        };
        for child in children {
            // The listing is of current content, and the folder is read again.
            if child.content_type != FOLDER_CONTENT_TYPE
                || child.id == except
                || !holds_folder_title(None, &child.title, title)
            {
                continue;
            }
            if self.folder_still_holds(&child.id, title).await? {
                return Ok(Some(FolderTitleHolder {
                    id: child.id,
                    title: child.title,
                }));
            }
        }
        Ok(None)
    }

    /// Whether folder `folder_id`, read now, is current and holds `title`.
    async fn folder_still_holds(&self, folder_id: &str, title: &str) -> Result<bool> {
        Ok(self
            .find_folder_response(folder_id)
            .await?
            .is_ok_and(|folder| holds_folder_title(folder.status.as_deref(), &folder.title, title)))
    }
}

/// A current folder found to hold a title.
struct FolderTitleHolder {
    id: String,
    title: String,
}

/// Whether a folder of `status` titled `held` holds `title`: a current folder
/// does, comparing the titles without case and surrounding space.
fn holds_folder_title(status: Option<&str>, held: &str, title: &str) -> bool {
    is_current(status) && held.trim().to_lowercase() == title.trim().to_lowercase()
}

/// The end of a refusal over folder title `holder` of space `space_key`.
fn folder_held_by(space_key: &str, holder: &FolderTitleHolder) -> String {
    format!(
        "is taken in space {space_key}: folder {} is titled {:?}, and Confluence allows one \
         folder per title in a space, ignoring case",
        holder.id, holder.title
    )
}

/// Whether a person filter names the authenticated user.
fn is_me(who: &str) -> bool {
    who.eq_ignore_ascii_case("me")
}

/// A filter value without surrounding space; a blank one is an error rather
/// than a filter that matches nothing, or, for a space key, the wrong space.
fn nonblank<'a>(value: &'a Option<String>, what: &str) -> Result<Option<&'a str>> {
    match value.as_deref().map(str::trim) {
        Some("") => anyhow::bail!("The {what} filter is empty"),
        other => Ok(other),
    }
}

/// Rejects a label name that names no label.
fn check_label_name(name: &str) -> Result<()> {
    if name.is_empty() {
        anyhow::bail!("Invalid label name: it must not be empty");
    }
    Ok(())
}

/// `items` joined by `separator`, or `none`.
fn listed_or_none(items: &[String], separator: &str) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(separator)
    }
}

/// What adding labels to a page or blog post did
/// ([`ConfluenceApi::add_labels_to`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLabelsAdded {
    /// The labels that were added.
    pub added: Vec<String>,
    /// The labels it already had.
    pub already_present: Vec<String>,
}

impl ContentLabelsAdded {
    /// Splits `sent`, the names of a request, by the labels `on` the content
    /// before it. Only a `global` label is one the request would add: a
    /// personal or team label of the same name is another label.
    fn of(sent: Vec<String>, on: &[ConfluenceLabel]) -> Self {
        let (already_present, added) = sent.into_iter().partition(|name| {
            let name = name.to_lowercase();
            on.iter()
                .any(|label| label.prefix == "global" && label.name.to_lowercase() == name)
        });
        Self {
            added,
            already_present,
        }
    }
}

/// The label names a request is about: each without surrounding whitespace
/// (which no label can hold), and once however its case is written, as
/// Confluence ignores it.
///
/// Fails on the first blank name, so one bad name stops the whole request
/// before anything is sent.
pub(crate) fn label_names(labels: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for label in labels {
        let name = label.trim_matches(is_label_whitespace);
        check_label_name(name)?;
        if seen.insert(name.to_lowercase()) {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// The punctuation Confluence refuses in a label (`label.contains.invalid.chars`).
///
/// Space and comma are on Confluence's list too, but a request with one is not
/// refused: Confluence splits the name into several labels there.
const LABEL_FORBIDDEN_PUNCTUATION: &str = "!#&()*.:;<>?@[]^";

/// Whether Confluence counts `c` as whitespace in a label.
///
/// It does as Java's `Character.isWhitespace` does: the Unicode white space
/// other than the no-break spaces (U+00A0, U+2007, U+202F) and U+0085, plus
/// the separators U+001C to U+001F.
fn is_label_whitespace(c: char) -> bool {
    ('\u{1c}'..='\u{1f}').contains(&c)
        || (c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}'))
}

/// Whether Confluence refuses `c` in a label, leaving aside the space and the
/// comma, at which it splits a label instead.
///
/// NUL is refused too, wherever it is: Confluence fails on a leading or inner
/// one with an HTTP 500 rather than naming it, and drops a trailing one, so
/// the label would not be stored as given. It accepts every other control
/// character that is not whitespace.
fn is_forbidden_label_char(c: char) -> bool {
    c != ' ' && (c == '\0' || LABEL_FORBIDDEN_PUNCTUATION.contains(c) || is_label_whitespace(c))
}

/// The longest label Confluence takes (`label.name.is.too.long`), as
/// [`label_length`] counts it.
const LABEL_MAX_LENGTH: usize = 255;

/// The length of a label as Confluence measures it against
/// [`LABEL_MAX_LENGTH`]: in UTF-16 code units, so a character outside the
/// Basic Multilingual Plane counts as two, of the lowercased name, so a
/// character whose lowercase is longer (`İ`) counts as that. Neither bytes nor
/// characters are what it counts.
fn label_length(name: &str) -> usize {
    name.to_lowercase().encode_utf16().count()
}

/// How many characters of a label an error quotes before eliding the rest.
const LABEL_QUOTE_CHARS: usize = 40;

/// A label quoted for an error, cut short with "…" past
/// [`LABEL_QUOTE_CHARS`] characters so a long one does not flood it.
fn quoted_label(name: &str) -> String {
    match name.char_indices().nth(LABEL_QUOTE_CHARS) {
        Some((end, _)) => format!("{:?}", format!("{}…", &name[..end])),
        None => format!("{name:?}"),
    }
}

/// Rejects the names Confluence would not store as one label each: those it
/// splits (at a space or a comma), and those it refuses (with a forbidden
/// character, or for being too long). Every such name is named, so one run
/// finds them all.
fn check_labels_can_be_added(names: &[String]) -> Result<()> {
    let mut split = Vec::new();
    let mut forbidden = Vec::new();
    let mut too_long = Vec::new();
    for name in names {
        let quoted = quoted_label(name);
        if name.contains([' ', ',']) {
            split.push(quoted.clone());
        } else {
            // A name Confluence splits is not measured whole: it would store
            // the parts.
            let length = label_length(name);
            if length > LABEL_MAX_LENGTH {
                too_long.push(format!("{quoted} ({length} long)"));
            }
        }
        let mut chars: Vec<char> = Vec::new();
        for c in name.chars().filter(|&c| is_forbidden_label_char(c)) {
            if !chars.contains(&c) {
                chars.push(c);
            }
        }
        if !chars.is_empty() {
            let chars: Vec<String> = chars.iter().map(|c| format!("{c:?}")).collect();
            forbidden.push(format!("{quoted} (has {})", chars.join(", ")));
        }
    }

    let mut problems = Vec::new();
    if !split.is_empty() {
        problems.push(format!(
            "{} {}: Confluence splits a label at spaces and commas, so it would add several. \
             Join the words with \"-\" or \"_\", or list the labels separately",
            label_name_noun(split.len()),
            split.join(", ")
        ));
    }
    if !forbidden.is_empty() {
        problems.push(format!(
            "{} {}: Confluence does not allow any of {}, NUL, or whitespace other than a space \
             in a label",
            label_name_noun(forbidden.len()),
            forbidden.join(", "),
            LABEL_FORBIDDEN_PUNCTUATION
                .chars()
                .map(String::from)
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if !too_long.is_empty() {
        problems.push(format!(
            "{} {}: Confluence allows at most {LABEL_MAX_LENGTH} characters in a label, counting \
             one outside the Basic Multilingual Plane (such as an emoji) as two",
            label_name_noun(too_long.len()),
            too_long.join(", ")
        ));
    }
    if problems.is_empty() {
        return Ok(());
    }
    anyhow::bail!("{}. Nothing was added.", problems.join(". "))
}

/// "Invalid label name" or "Invalid label names", by how many there are.
fn label_name_noun(count: usize) -> &'static str {
    if count == 1 {
        "Invalid label name"
    } else {
        "Invalid label names"
    }
}

/// The name of a local file, as the default name of its attachment.
fn local_file_name(path: &Path) -> Result<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow::anyhow!("File path has no filename component"))
}

/// Returns the name Confluence will store for a requested attachment name,
/// rejecting one it would store as something else.
///
/// Confluence trims surrounding spaces, treats `/` and `\` as path separators
/// and keeps only what follows the last one, and fails on control characters.
fn storable_attachment_name(requested: &str) -> Result<String> {
    let name = requested.trim_matches(|c: char| c <= ' ');
    if name.is_empty() {
        anyhow::bail!("Invalid attachment filename {requested:?}: it must not be empty");
    }
    if name
        .chars()
        .any(|c| matches!(c, '/' | '\\') || c.is_control())
    {
        anyhow::bail!(
            "Invalid attachment filename {requested:?}: it must not contain \"/\", \"\\\" or \
             control characters. Choose another filename."
        );
    }
    Ok(name.to_string())
}

/// Builds the multipart form that uploads `file_path` as an attachment called
/// `name`, streaming the file.
async fn attachment_form(
    file_path: &Path,
    name: &str,
    comment: Option<&str>,
    minor_edit: bool,
) -> Result<reqwest::multipart::Form> {
    let metadata = tokio::fs::metadata(file_path)
        .await
        .with_context(|| format!("Failed to read file metadata for {}", file_path.display()))?;
    if metadata.is_dir() {
        anyhow::bail!("Cannot upload {}: it is a directory", file_path.display());
    }
    let file = tokio::fs::File::open(file_path)
        .await
        .with_context(|| format!("Failed to open {}", file_path.display()))?;
    let mime = mime_guess::from_path(file_path).first_or_octet_stream();
    let body = reqwest::Body::wrap_stream(ReaderStream::new(file));
    let part = reqwest::multipart::Part::stream_with_length(body, metadata.len())
        .mime_str(mime.essence_str())
        .with_context(|| format!("Invalid MIME type for {}", file_path.display()))?;

    // Confluence reads `filename="…"` literally, so the backslash that escapes
    // a quote there is taken as a path separator and cuts the name short. A
    // name with a quote is sent percent-encoded in a `filename*` parameter
    // instead. reqwest cannot express that parameter, so it travels behind the
    // field name, which `percent_encode_noop` writes out verbatim between the
    // quotes of `name="…"`.
    let mut form = if name.contains('"') {
        let field = format!("file\"; filename*=utf-8''{}; x=\"", query_value(name));
        reqwest::multipart::Form::new()
            .percent_encode_noop()
            .part(field, part)
    } else {
        reqwest::multipart::Form::new().part("file", part.file_name(name.to_string()))
    };
    if let Some(c) = comment {
        form = form.text("comment", c.to_string());
    }
    Ok(form.text("minorEdit", if minor_edit { "true" } else { "false" }))
}

/// Fails if Confluence stored an upload under a name other than the one sent.
fn check_stored_name(attachment: &ConfluenceAttachment, sent: &str) -> Result<()> {
    if attachment.title != sent {
        anyhow::bail!(
            "The file was uploaded, but Confluence stored attachment {} as {:?}, not {sent:?}",
            attachment.id,
            attachment.title
        );
    }
    Ok(())
}

/// Resolves a Confluence attachment download link to an absolute URL.
///
/// The v1/v2 APIs report `downloadLink` as a path relative to the Confluence
/// context root (e.g. `/download/attachments/123/foo.png?...`). Absolute URLs
/// pass through unchanged; root-relative paths that already carry the `/wiki`
/// context prefix are joined to the bare instance origin; all other
/// root-relative (and bare-relative) paths get the `/wiki` prefix added.
fn resolve_attachment_download_url(instance_url: &str, link: &str) -> String {
    if link.starts_with("http://") || link.starts_with("https://") {
        return link.to_string();
    }
    let base = instance_url.trim_end_matches('/');
    if link == "/wiki" || link.starts_with("/wiki/") {
        format!("{base}{link}")
    } else if let Some(rest) = link.strip_prefix('/') {
        format!("{base}/wiki/{rest}")
    } else {
        format!("{base}/wiki/{link}")
    }
}

/// Extracts the `cursor` query parameter value from a `_links.next` URL or path.
fn extract_cursor_from_next(next: &str) -> Option<String> {
    let query_start = next.find('?')?;
    let query = &next[query_start + 1..];
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let key = it.next()?;
        let value = it.next().unwrap_or("");
        if key == "cursor" {
            return Some(percent_decode(value));
        }
    }
    None
}

/// Decodes a single `%xx`-style percent-encoded string back to UTF-8.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolves a user-supplied version reference against a list of
/// [`PageVersion`] records returned by [`ConfluenceApi::list_page_versions`].
///
/// Accepts:
/// - `"latest"` — the newest known version (`versions[0].number`).
/// - `"previous"` — the version immediately before `relative_to`.
/// - `"v-N"` (e.g. `"v-2"`) — the version `relative_to - N`.
/// - Numeric (`"5"`) — that exact version; must be present in `versions`.
/// - ISO 8601 date or timestamp — the most recent version created at or before
///   it. Detected when the input contains `-` or `T`; see
///   `parse_version_date` for how one without a time or offset is read.
///
/// `relative_to` anchors `"previous"` and `"v-N"`. Pass the resolved `to`
/// version when resolving `from`, so `previous` always means "one before
/// `to`" regardless of what `to` itself is.
///
/// `versions` must be ordered newest-first (the natural shape returned by
/// `list_page_versions`). `content_type` is what the errors call the history's
/// content: a page or a blog post.
pub fn resolve_version(
    raw: &str,
    versions: &[PageVersion],
    relative_to: u32,
    content_type: ConfluenceContentType,
) -> Result<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("version reference must not be empty");
    }
    if versions.is_empty() {
        anyhow::bail!("{} has no versions", content_type.capitalized());
    }

    if trimmed.eq_ignore_ascii_case("latest") {
        return Ok(versions[0].number);
    }
    if trimmed.eq_ignore_ascii_case("previous") {
        return offset_from(relative_to, 1, versions, content_type);
    }
    if let Some(rest) = trimmed
        .strip_prefix("v-")
        .or_else(|| trimmed.strip_prefix("V-"))
    {
        let offset: u32 = rest.parse().with_context(|| {
            format!("Invalid relative version offset \"{trimmed}\"; expected v-N with N > 0")
        })?;
        if offset == 0 {
            anyhow::bail!("Relative version offset must be > 0; got \"{trimmed}\"");
        }
        return offset_from(relative_to, offset, versions, content_type);
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let n: u32 = trimmed
            .parse()
            .with_context(|| format!("Invalid version number \"{trimmed}\""))?;
        if !versions.iter().any(|v| v.number == n) {
            anyhow::bail!("Version {n} not found in {content_type} history");
        }
        return Ok(n);
    }
    if trimmed.contains('-') || trimmed.contains('T') {
        // ISO 8601 date: pick the latest version created at or before it.
        // `versions` is newest-first, so the first match wins.
        let bound = parse_version_date(trimmed)?;
        for v in versions {
            if v.created_instant().is_some_and(|at| at <= bound) {
                return Ok(v.number);
            }
        }
        anyhow::bail!("No version found at or before \"{trimmed}\"");
    }

    anyhow::bail!(
        "Could not parse \"{trimmed}\" as a version reference; expected \
         \"latest\", \"previous\", \"v-N\", a numeric version (e.g. \"5\"), \
         or an ISO 8601 date (e.g. \"2026-01-01T00:00:00Z\")"
    )
}

fn offset_from(
    anchor: u32,
    offset: u32,
    versions: &[PageVersion],
    content_type: ConfluenceContentType,
) -> Result<u32> {
    if anchor <= offset {
        anyhow::bail!(
            "Cannot resolve v-{offset} relative to version {anchor}: out of range \
             (would be {} or lower)",
            i64::from(anchor) - i64::from(offset)
        );
    }
    let target = anchor - offset;
    if !versions.iter().any(|v| v.number == target) {
        anyhow::bail!(
            "Version {target} not found in {content_type} history \
             (resolved from anchor {anchor} - {offset})"
        );
    }
    Ok(target)
}

/// Picks an [`InlineAnchor`] match index given the live page's match count
/// and the user's 1-based `--match-index` (if any).
///
/// See [`ConfluenceApi::resolve_anchor`] for the full anchor-resolution
/// contract; this is the pure-logic half, factored out for direct unit
/// testing without an HTTP fixture.
fn resolve_anchor_indices(
    anchor_text: &str,
    match_count: usize,
    match_index_1based: Option<usize>,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> Result<InlineAnchor> {
    if match_count == 0 {
        anyhow::bail!(
            "anchor text {anchor_text:?} not found on {content_type} {page_id}; \
             cannot create inline comment. Text in code blocks does not count, and text from \
             neighbouring blocks is joined with nothing between"
        );
    }
    let index = if let Some(i) = match_index_1based {
        if i == 0 || i > match_count {
            anyhow::bail!(
                "--match-index {i} out of range; anchor text {anchor_text:?} appears \
                 {match_count} time(s) on {content_type} {page_id} (valid range: 1..={match_count})"
            );
        }
        i - 1
    } else {
        if match_count > 1 {
            anyhow::bail!(
                "anchor text {anchor_text:?} appears {match_count} times on {content_type} {page_id}; \
                 specify --match-index <1..={match_count}> to choose which occurrence"
            );
        }
        0
    };
    Ok(InlineAnchor {
        text: anchor_text.to_string(),
        match_index: index,
        match_count,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_types::{
        ConfluenceLabelEntry, ConfluenceVersionEntry, CopyItem,
    };

    #[test]
    fn confluence_api_backend_name() {
        let client =
            AtlassianClient::new("https://org.atlassian.net", "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert_eq!(api.backend_name(), "confluence");
    }

    // ── CommentKind ────────────────────────────────────────────────

    #[test]
    fn comment_kind_endpoint_segment() {
        assert_eq!(CommentKind::Footer.endpoint_segment(), "footer-comments");
        assert_eq!(CommentKind::Inline.endpoint_segment(), "inline-comments");
    }

    #[test]
    fn comment_kind_serializes_lowercase() {
        let footer = serde_json::to_string(&CommentKind::Footer).unwrap();
        let inline = serde_json::to_string(&CommentKind::Inline).unwrap();
        assert_eq!(footer, "\"footer\"");
        assert_eq!(inline, "\"inline\"");
    }

    #[test]
    fn comment_kind_display() {
        assert_eq!(CommentKind::Footer.to_string(), "footer");
        assert_eq!(CommentKind::Inline.to_string(), "inline");
    }

    // ── resolve_anchor_indices ─────────────────────────────────────

    /// Mounts page `12345` holding `content`, and its space.
    async fn mock_anchor_page(content: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let adf = serde_json::json!({"version": 1, "type": "doc", "content": content});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "T", "status": "current", "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": adf.to_string()}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        server
    }

    /// A paragraph, a code block and a paragraph that all say `apple`.
    fn prose_around_code() -> serde_json::Value {
        let block = |kind: &str, text: &str| serde_json::json!({"type": kind, "content": [{"type": "text", "text": text}]});
        serde_json::json!([
            block("paragraph", "apple one."),
            block("codeBlock", "let apple = only_here;"),
            block("paragraph", "apple two"),
        ])
    }

    async fn resolve(
        server: &wiremock::MockServer,
        text: &str,
        match_index: Option<usize>,
    ) -> Result<InlineAnchor> {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        ConfluenceApi::new(client)
            .resolve_anchor("12345", text, match_index)
            .await
    }

    #[tokio::test]
    async fn inline_comment_counts_matches_outside_code_blocks_only() {
        let server = mock_anchor_page(prose_around_code()).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "inlineCommentProperties": {
                    "textSelection": "apple",
                    "textSelectionMatchCount": 2,
                    "textSelectionMatchIndex": 1
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let anchor = resolve(&server, "apple", Some(2)).await.unwrap();
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let adf = crate::atlassian::adf_validated::markdown_to_validated_adf("c").unwrap();
        ConfluenceApi::new(client)
            .add_inline_page_comment("12345", &adf, &anchor)
            .await
            .unwrap();

        let err = resolve(&server, "only_here", None).await.unwrap_err();
        assert!(err.to_string().contains("only in a code block"), "{err}");
    }

    /// Confluence puts nothing between blocks.
    #[tokio::test]
    async fn inline_comment_matches_run_across_blocks_without_a_separator() {
        let server = mock_anchor_page(prose_around_code()).await;
        let anchor = resolve(&server, "one.apple", None).await.unwrap();
        assert_eq!((anchor.match_count, anchor.match_index), (1, 0));

        let err = resolve(&server, "one. apple", None).await.unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn resolve_anchor_indices_not_found_errors() {
        let err = resolve_anchor_indices("missing", 0, None, ConfluenceContentType::Page, "PAGE")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"), "got: {msg}");
        assert!(msg.contains("PAGE"), "got: {msg}");
    }

    #[test]
    fn resolve_anchor_indices_unique_match_uses_zero() {
        let a =
            resolve_anchor_indices("phrase", 1, None, ConfluenceContentType::Page, "PAGE").unwrap();
        assert_eq!(a.match_index, 0);
        assert_eq!(a.match_count, 1);
        assert_eq!(a.text, "phrase");
    }

    #[test]
    fn resolve_anchor_indices_ambiguous_without_match_index_errors() {
        let err = resolve_anchor_indices("phrase", 3, None, ConfluenceContentType::Page, "PAGE")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("appears 3 times"), "got: {msg}");
        assert!(msg.contains("--match-index"), "got: {msg}");
    }

    #[test]
    fn resolve_anchor_indices_ambiguous_with_valid_match_index() {
        let a = resolve_anchor_indices("phrase", 3, Some(2), ConfluenceContentType::Page, "PAGE")
            .unwrap();
        assert_eq!(a.match_index, 1); // 2-based -> 1-based zero-indexed
        assert_eq!(a.match_count, 3);
    }

    #[test]
    fn resolve_anchor_indices_match_index_zero_rejected() {
        let err = resolve_anchor_indices("phrase", 3, Some(0), ConfluenceContentType::Page, "PAGE")
            .unwrap_err();
        assert!(err.to_string().contains("out of range"));
    }

    #[test]
    fn resolve_anchor_indices_match_index_too_large_rejected() {
        let err = resolve_anchor_indices("phrase", 3, Some(4), ConfluenceContentType::Page, "PAGE")
            .unwrap_err();
        assert!(err.to_string().contains("out of range"));
    }

    // ── resolve_anchor (HTTP) ──────────────────────────────────────

    async fn mock_page_with_text(server: &wiremock::MockServer, id: &str, text: &str) {
        let adf_value = format!(
            "{{\"version\":1,\"type\":\"doc\",\"content\":[{{\"type\":\"paragraph\",\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}]}}",
            serde_json::Value::String(text.to_string())
        );
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": adf_value}}
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    fn mock_confluence_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    #[tokio::test]
    async fn resolve_anchor_unique_match_succeeds() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_text(&server, "12345", "the unique anchor phrase appears here").await;
        let api = mock_confluence_api(&server);
        let anchor = api
            .resolve_anchor("12345", "the unique anchor phrase", None)
            .await
            .unwrap();
        assert_eq!(anchor.match_count, 1);
        assert_eq!(anchor.match_index, 0);
    }

    #[tokio::test]
    async fn resolve_anchor_not_found_errors() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_text(&server, "12345", "nothing relevant").await;
        let api = mock_confluence_api(&server);
        let err = api
            .resolve_anchor("12345", "missing", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn resolve_anchor_on_body_less_page_errors_with_not_found() {
        // A Confluence page can come back with a null body; the resolver
        // must treat it as plain-text "" rather than panicking.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Empty",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": null
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let err = api
            .resolve_anchor("12345", "anything", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    // ── add_inline_page_comment ────────────────────────────────────

    #[tokio::test]
    async fn add_inline_page_comment_posts_anchor_payload() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "pageId": "12345",
                "inlineCommentProperties": {
                    "textSelection": "phrase",
                    "textSelectionMatchCount": 2,
                    "textSelectionMatchIndex": 1
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let anchor = InlineAnchor {
            text: "phrase".to_string(),
            match_index: 1,
            match_count: 2,
        };
        let id = api
            .add_inline_page_comment("12345", &adf, &anchor)
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("ic1"));
    }

    #[tokio::test]
    async fn add_inline_page_comment_propagates_http_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("upstream"))
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let anchor = InlineAnchor {
            text: "phrase".to_string(),
            match_index: 0,
            match_count: 1,
        };
        let err = api
            .add_inline_page_comment("12345", &adf, &anchor)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    // ── add_comment_reply ──────────────────────────────────────────

    /// Mounts the read of the comment being replied to.
    async fn mount_reply_parent(
        server: &wiremock::MockServer,
        kind: CommentKind,
        id: &str,
        detail: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{}/{id}",
                kind.endpoint_segment()
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(detail))
            .expect(1)
            .mount(server)
            .await;
    }

    /// The JSON body of the one POST the server received.
    async fn posted_body(server: &wiremock::MockServer) -> serde_json::Value {
        let posts: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .collect();
        assert_eq!(posts.len(), 1);
        serde_json::from_slice(&posts[0].body).unwrap()
    }

    #[tokio::test]
    async fn add_comment_reply_posts_parent_id_to_each_kind_endpoint() {
        for kind in [CommentKind::Footer, CommentKind::Inline] {
            let server = wiremock::MockServer::start().await;
            mount_reply_parent(
                &server,
                kind,
                "555",
                serde_json::json!({"id": "555", "version": {"number": 1}}),
            )
            .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/{}",
                    kind.endpoint_segment()
                )))
                .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                    serde_json::json!({"id": "900", "pageId": "12345", "parentCommentId": "555"}),
                ))
                .expect(1)
                .mount(&server)
                .await;

            let api = mock_confluence_api(&server);
            let reply = api
                .add_comment_reply("555", kind, &ValidatedAdfDocument::empty())
                .await
                .unwrap();
            assert_eq!(
                reply,
                CommentReply {
                    id: Some("900".to_string()),
                    kind,
                    requested_parent_id: "555".to_string(),
                    parent_id: "555".to_string(),
                    thread_resolution_status: None,
                    thread_status_unknown: false,
                }
            );

            // A reply names its parent comment, not the page, and carries no
            // inline-comment properties, which apply only to a thread's first
            // comment.
            let body = posted_body(&server).await;
            assert_eq!(body["parentCommentId"], "555");
            assert_eq!(body["body"]["representation"], "atlas_doc_format");
            let adf: serde_json::Value =
                serde_json::from_str(body["body"]["value"].as_str().unwrap()).unwrap();
            assert_eq!(adf["type"], "doc");
            let keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
            assert_eq!(keys, ["body", "parentCommentId"], "{kind}: {body}");
        }
    }

    #[tokio::test]
    async fn add_comment_reply_succeeds_when_the_response_names_no_id() {
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Inline,
            "555",
            serde_json::json!({"id": "555", "resolutionStatus": "open", "version": {"number": 1}}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        // The reply was posted, so a missing ID is no failure to retry.
        let reply = mock_confluence_api(&server)
            .add_comment_reply("555", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(
            reply,
            CommentReply {
                id: None,
                kind: CommentKind::Inline,
                requested_parent_id: "555".to_string(),
                parent_id: "555".to_string(),
                thread_resolution_status: Some("open".to_string()),
                thread_status_unknown: false,
            }
        );
        assert_eq!(posted_body(&server).await["parentCommentId"], "555");
    }

    #[tokio::test]
    async fn add_comment_reply_reports_the_thread_an_inline_reply_to_a_reply_joined() {
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Inline,
            "r1",
            serde_json::json!({"id": "r1", "parentCommentId": "c1", "version": {"number": 1}}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"parentCommentId": "r1"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "n1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("r1", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.requested_parent_id, "r1");
        assert_eq!(reply.parent_id, "c1");
    }

    #[tokio::test]
    async fn add_comment_reply_reads_the_status_of_the_thread_an_inline_reply_joins() {
        // A reply carries no resolution status of its own; the thread's first
        // comment has it.
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Inline,
            "r1",
            serde_json::json!({"id": "r1", "parentCommentId": "c1"}),
        )
        .await;
        mount_reply_parent(
            &server,
            CommentKind::Inline,
            "c1",
            serde_json::json!({"id": "c1", "resolutionStatus": "resolved"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "n1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("r1", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.parent_id, "c1");
        assert_eq!(reply.thread_resolution_status.as_deref(), Some("resolved"));
    }

    #[tokio::test]
    async fn add_comment_reply_nests_a_footer_reply_to_a_reply() {
        // Confluence's response names the thread's first comment as the
        // parent of a footer reply to a reply, although it nests the reply
        // under the comment named.
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Footer,
            "r1",
            serde_json::json!({"id": "r1", "parentCommentId": "c1"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "n1", "parentCommentId": "c1"})),
            )
            .mount(&server)
            .await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("r1", CommentKind::Footer, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.parent_id, "r1");
    }

    #[tokio::test]
    async fn add_comment_reply_carries_the_thread_resolution_status() {
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Inline,
            "c1",
            serde_json::json!({"id": "c1", "resolutionStatus": "resolved"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "n1", "parentCommentId": "c1"})),
            )
            .mount(&server)
            .await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("c1", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.thread_resolution_status.as_deref(), Some("resolved"));
    }

    #[tokio::test]
    async fn add_comment_reply_ignores_a_status_on_a_footer_comment() {
        // Footer comments cannot be resolved or reopened, so a status
        // Confluence reports on one must not lead to a `reopen` note.
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Footer,
            "c1",
            serde_json::json!({"id": "c1", "resolutionStatus": "resolved"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "n1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("c1", CommentKind::Footer, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.thread_resolution_status, None);
        assert!(!reply.thread_status_unknown);
    }

    /// Mounts an inline reply `r1` whose thread starts at `c1`, the read of
    /// `c1` answering `root_status`, and the reply's POST.
    async fn mount_inline_reply_to_reply(server: &wiremock::MockServer, root_status: u16) {
        mount_reply_parent(
            server,
            CommentKind::Inline,
            "r1",
            serde_json::json!({"id": "r1", "parentCommentId": "c1", "resolutionStatus": "open"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c1"))
            .respond_with(wiremock::ResponseTemplate::new(root_status).set_body_string("no"))
            .expect(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "n1"})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn add_comment_reply_posts_when_the_thread_cannot_be_read() {
        // The thread's status only adds a note, so a failed read of its first
        // comment leaves the status unknown instead of stopping the reply.
        let server = wiremock::MockServer::start().await;
        mount_inline_reply_to_reply(&server, 403).await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("r1", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.id.as_deref(), Some("n1"));
        assert_eq!(reply.parent_id, "c1");
        assert_eq!(reply.thread_resolution_status, None);
        assert!(reply.thread_status_unknown);
    }

    #[tokio::test]
    async fn add_comment_reply_does_not_take_a_missing_thread_for_an_open_one() {
        // The reply's own status is not the thread's, so a first comment that
        // cannot be found leaves the status unknown rather than `open`.
        let server = wiremock::MockServer::start().await;
        mount_inline_reply_to_reply(&server, 404).await;

        let reply = mock_confluence_api(&server)
            .add_comment_reply("r1", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(reply.thread_resolution_status, None);
        assert!(reply.thread_status_unknown);
    }

    #[tokio::test]
    async fn add_comment_reply_refuses_a_parent_missing_on_the_kind_endpoint() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;

        let err = mock_confluence_api(&server)
            .add_comment_reply("555", CommentKind::Footer, &ValidatedAdfDocument::empty())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Footer comment 555 does not exist, or you cannot see it, so nothing was posted"
        );
    }

    #[tokio::test]
    async fn add_comment_reply_propagates_a_failed_parent_read() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let err = mock_confluence_api(&server)
            .add_comment_reply("555", CommentKind::Inline, &ValidatedAdfDocument::empty())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
    }

    #[tokio::test]
    async fn add_comment_reply_propagates_a_failed_post() {
        let server = wiremock::MockServer::start().await;
        mount_reply_parent(
            &server,
            CommentKind::Footer,
            "555",
            serde_json::json!({"id": "555"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("upstream"))
            .mount(&server)
            .await;

        let adf = ValidatedAdfDocument::trust(adf_with_panel_expand());
        let err = mock_confluence_api(&server)
            .add_comment_reply("555", CommentKind::Footer, &adf)
            .await
            .unwrap_err();
        // The diagnosis is under what is said of a create answered 500.
        let msg = format!("{err:#}");
        assert!(msg.contains("HTTP 500"), "{msg}");
        assert!(msg.contains("Diagnosis:"), "{msg}");
    }

    #[tokio::test]
    async fn add_comment_reply_rejects_an_unsafe_comment_id() {
        let server = wiremock::MockServer::start().await;
        let err = mock_confluence_api(&server)
            .add_comment_reply(
                "../555",
                CommentKind::Footer,
                &ValidatedAdfDocument::empty(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("comment ID"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── get_page_inline_comments (properties) ──────────────────────

    #[tokio::test]
    async fn get_page_inline_comments_captures_marker_and_original_selection() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "ic1",
                        "version": {"authorId": "alice", "createdAt": "2026-01-01T00:00:00Z"},
                        "properties": {
                            "inlineMarkerRef": "marker-abc",
                            "inlineOriginalSelection": "the original highlight"
                        }
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let comments = api.get_page_inline_comments("12345").await.unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].inline_marker_ref.as_deref(), Some("marker-abc"));
        assert_eq!(
            comments[0].inline_original_selection.as_deref(),
            Some("the original highlight")
        );
    }

    #[tokio::test]
    async fn an_empty_inline_marker_is_read_as_none() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "ic1",
                        "properties": {
                            "inlineMarkerRef": "",
                            "inlineOriginalSelection": "the original highlight"
                        }
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let comments = api.get_page_inline_comments("12345").await.unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].inline_marker_ref, None);
        assert_eq!(
            comments[0].inline_original_selection.as_deref(),
            Some("the original highlight")
        );
    }

    #[tokio::test]
    async fn inline_comments_are_listed_through_the_content_api() {
        let server = wiremock::MockServer::start().await;
        for path in [
            "/wiki/api/v2/pages/12345/inline-comments",
            "/wiki/api/v2/blogposts/777/inline-comments",
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"results": [{
                        "id": "ic1",
                        "resolutionStatus": "open",
                        "properties": {"inlineMarkerRef": "marker-abc"}
                    }]}),
                ))
                .mount(&server)
                .await;
        }
        let api = mock_confluence_api(&server);
        for comments in [
            AtlassianApi::get_inline_comments(&api, "12345").await,
            api.content(ConfluenceContentType::BlogPost)
                .get_inline_comments("777")
                .await,
        ] {
            let comments = comments.unwrap();
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0].kind, CommentKind::Inline);
            assert_eq!(comments[0].inline_marker_ref.as_deref(), Some("marker-abc"));
        }
    }

    #[tokio::test]
    async fn get_page_comments_footer_has_no_inline_properties() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "fc1",
                        "version": {"authorId": "bob", "createdAt": "2026-01-01T00:00:00Z"}
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let comments = api.get_page_comments("12345").await.unwrap();
        assert_eq!(comments.len(), 1);
        assert!(comments[0].inline_marker_ref.is_none());
        assert!(comments[0].inline_original_selection.is_none());
    }

    // ── get_comment_replies ────────────────────────────────────────

    #[tokio::test]
    async fn get_comment_replies_inline_kind() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/abc/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "r1", "version": {"authorId": "alice", "createdAt": "2026-01-01T00:00:00Z"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let api = mock_confluence_api(&server);
        let replies = api
            .get_comment_replies("abc", CommentKind::Inline)
            .await
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].kind, CommentKind::Inline);
        assert_eq!(replies[0].parent_comment_id.as_deref(), Some("abc"));
    }

    /// Mounts the `children` listing of each footer comment, each expected
    /// `expect` times.
    async fn mount_footer_children(
        server: &wiremock::MockServer,
        listings: &[(&str, serde_json::Value)],
        expect: u64,
    ) {
        for (parent, children) in listings {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/footer-comments/{parent}/children"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": children})),
                )
                .expect(expect)
                .mount(server)
                .await;
        }
    }

    /// The `(id, parent)` of each comment, in order.
    fn ids_and_parents(comments: &[ConfluenceComment]) -> Vec<(&str, &str)> {
        comments
            .iter()
            .map(|c| (c.id.as_str(), c.parent_comment_id.as_deref().unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn get_comment_reply_tree_lists_a_two_level_footer_thread_in_order() {
        // c1 ── r1 ── r2
        //    └─ r3
        let server = wiremock::MockServer::start().await;
        mount_footer_children(
            &server,
            &[
                ("c1", serde_json::json!([{"id": "r1"}, {"id": "r3"}])),
                ("r1", serde_json::json!([{"id": "r2"}])),
                ("r2", serde_json::json!([])),
                ("r3", serde_json::json!([])),
            ],
            1,
        )
        .await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(
            ids_and_parents(&replies),
            [("r1", "c1"), ("r2", "r1"), ("r3", "c1")]
        );
    }

    #[tokio::test]
    async fn get_comment_reply_tree_stops_at_max_depth() {
        let server = wiremock::MockServer::start().await;
        mount_footer_children(
            &server,
            &[
                ("c1", serde_json::json!([{"id": "r1"}])),
                ("r1", serde_json::json!([{"id": "r2"}])),
            ],
            1,
        )
        .await;
        // r2 is at the last level asked for, so its replies are not read.
        mount_footer_children(&server, &[("r2", serde_json::json!([]))], 0).await;

        let api = mock_confluence_api(&server);
        let (replies, more) = api
            .get_comment_reply_tree("c1", CommentKind::Footer, 2, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(ids_and_parents(&replies), [("r1", "c1"), ("r2", "r1")]);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_max_depth_one_lists_direct_replies_only() {
        let server = wiremock::MockServer::start().await;
        mount_footer_children(&server, &[("c1", serde_json::json!([{"id": "r1"}]))], 1).await;
        mount_footer_children(&server, &[("r1", serde_json::json!([]))], 0).await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 1, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(ids_and_parents(&replies), [("r1", "c1")]);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_lists_an_inline_thread_without_walking_it() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/c1/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "r1"}, {"id": "r2"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Inline, 0, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(ids_and_parents(&replies), [("r1", "c1"), ("r2", "c1")]);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_lists_a_repeated_reply_once() {
        // A malformed listing that names a comment's ancestor as its reply
        // must not loop.
        let server = wiremock::MockServer::start().await;
        mount_footer_children(
            &server,
            &[
                ("c1", serde_json::json!([{"id": "r1"}])),
                ("r1", serde_json::json!([{"id": "c1"}, {"id": "r1"}])),
            ],
            1,
        )
        .await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(ids_and_parents(&replies), [("r1", "c1")]);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_stops_reading_at_the_limit() {
        // c1 ── r1 ── r2 ── r3: with a limit of 2, r2's replies are read only
        // to learn that there are more, and r3's are not read.
        let server = wiremock::MockServer::start().await;
        mount_footer_children(
            &server,
            &[
                ("c1", serde_json::json!([{"id": "r1"}])),
                ("r1", serde_json::json!([{"id": "r2"}])),
                ("r2", serde_json::json!([{"id": "r3"}])),
            ],
            1,
        )
        .await;
        mount_footer_children(&server, &[("r3", serde_json::json!([]))], 0).await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 2)
            .await
            .unwrap();
        assert_eq!(ids_and_parents(&replies), [("r1", "c1"), ("r2", "r1")]);
        assert!(more);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_at_the_limit_has_no_more() {
        let server = wiremock::MockServer::start().await;
        mount_footer_children(
            &server,
            &[
                ("c1", serde_json::json!([{"id": "r1"}])),
                ("r1", serde_json::json!([])),
            ],
            1,
        )
        .await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 1)
            .await
            .unwrap();
        assert_eq!(ids_and_parents(&replies), [("r1", "c1")]);
        assert!(!more);
    }

    /// Mounts a `GET` of `route`, below `/wiki/api/v2/`, answering `status`
    /// with `body`, and expected `expect` times.
    async fn mount_v2_get(
        server: &wiremock::MockServer,
        route: &str,
        status: u16,
        body: serde_json::Value,
        expect: u64,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/{route}")))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
            .expect(expect)
            .mount(server)
            .await;
    }

    /// Cloud's answer to a listing of the replies of a comment that does not
    /// exist, and to other mistakes.
    fn invalid_input() -> serde_json::Value {
        serde_json::json!({"errors": [{"status": 400, "title": "Invalid input"}]})
    }

    /// A reply that has been edited, so its first version is read.
    fn edited(id: &str) -> serde_json::Value {
        serde_json::json!({"id": id, "version": {"number": 2}})
    }

    /// Mounts the read of `c1`, the comment that starts the thread.
    async fn mount_thread(server: &wiremock::MockServer, status: u16, expect: u64) {
        let body = serde_json::json!({"id": "c1"});
        mount_v2_get(server, "footer-comments/c1", status, body, expect).await;
    }

    #[tokio::test]
    async fn get_comment_reply_tree_skips_a_reply_deleted_while_it_is_read() {
        for status in [400, 404] {
            let server = wiremock::MockServer::start().await;
            mount_footer_children(
                &server,
                &[
                    ("c1", serde_json::json!([{"id": "r1"}, {"id": "r2"}])),
                    ("r2", serde_json::json!([])),
                ],
                1,
            )
            .await;
            let route = "footer-comments/r1/children";
            mount_v2_get(&server, route, status, invalid_input(), 1).await;
            let gone = serde_json::json!({});
            mount_v2_get(&server, "footer-comments/r1", 404, gone, 1).await;
            mount_thread(&server, 200, 1).await;

            let api = mock_confluence_api(&server);
            let (walked, warned) =
                warnings::collect(api.get_comment_reply_tree("c1", CommentKind::Footer, 0, 0))
                    .await;
            let (replies, more) = walked.unwrap();
            assert!(!more, "{status}");
            assert_eq!(
                warned,
                [
                    "comment r1 was deleted while the thread was read, so any replies to it are \
                  not listed"
                ]
            );
            assert_eq!(ids_and_parents(&replies), [("r1", "c1"), ("r2", "c1")]);
        }
    }

    /// The rejection of a listing is reported when the reply is still there,
    /// or when whether it is cannot be told.
    #[tokio::test]
    async fn get_comment_reply_tree_keeps_a_rejected_nested_listing_of_a_reply_not_gone() {
        for (listing, read) in [(400, 200), (400, 400), (400, 403), (400, 500), (404, 200)] {
            let server = wiremock::MockServer::start().await;
            mount_footer_children(&server, &[("c1", serde_json::json!([{"id": "r1"}]))], 1).await;
            let route = "footer-comments/r1/children";
            mount_v2_get(&server, route, listing, invalid_input(), 1).await;
            let body = serde_json::json!({"id": "r1"});
            mount_v2_get(&server, "footer-comments/r1", read, body, 1).await;

            let err = mock_confluence_api(&server)
                .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(&format!("HTTP {listing}")), "{read}: {err}");
            assert!(err.contains("Invalid input"), "{read}: {err}");
        }
    }

    /// Losing sight of the thread answers as a deleted reply does.
    #[tokio::test]
    async fn get_comment_reply_tree_does_not_skip_a_reply_of_a_thread_that_cannot_be_read() {
        for thread in [403, 404] {
            let server = wiremock::MockServer::start().await;
            mount_footer_children(&server, &[("c1", serde_json::json!([{"id": "r1"}]))], 1).await;
            let route = "footer-comments/r1/children";
            mount_v2_get(&server, route, 400, invalid_input(), 1).await;
            let gone = serde_json::json!({});
            mount_v2_get(&server, "footer-comments/r1", 404, gone, 1).await;
            mount_thread(&server, thread, 1).await;

            let err = mock_confluence_api(&server)
                .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("HTTP 400"), "{err:#}");
        }
    }

    #[tokio::test]
    async fn get_comment_reply_tree_propagates_a_failed_nested_listing() {
        let server = wiremock::MockServer::start().await;
        mount_footer_children(&server, &[("c1", serde_json::json!([{"id": "r1"}]))], 1).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/footer-comments/r1/children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("upstream"))
            .mount(&server)
            .await;
        // Only a 400 or a 404 can mean that the reply is gone.
        mount_v2_get(&server, "footer-comments/r1", 404, serde_json::json!({}), 0).await;

        let err = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("500"), "{err:#}");
    }

    #[tokio::test]
    async fn get_comment_reply_tree_leaves_out_a_reply_deleted_before_its_first_version_is_read() {
        // c1 ── r1 ── g1 (edited, then deleted)
        //    │     └─ g2
        //    ├─ r2 (edited, then deleted)
        //    └─ r3
        let server = wiremock::MockServer::start().await;
        // A listing holding a deleted comment is read again, to see that it
        // still can be.
        mount_footer_children(
            &server,
            &[
                (
                    "c1",
                    serde_json::json!([{"id": "r1"}, edited("r2"), {"id": "r3"}]),
                ),
                ("r1", serde_json::json!([edited("g1"), {"id": "g2"}])),
            ],
            2,
        )
        .await;
        mount_footer_children(
            &server,
            &[("g2", serde_json::json!([])), ("r3", serde_json::json!([]))],
            1,
        )
        .await;
        for id in ["r2", "g1"] {
            let gone = serde_json::json!({});
            let version = format!("footer-comments/{id}/versions/1");
            mount_v2_get(&server, &version, 404, gone.clone(), 1).await;
            mount_v2_get(&server, &format!("footer-comments/{id}"), 404, gone, 1).await;
        }

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
            .await
            .unwrap();
        assert!(!more);
        assert_eq!(
            ids_and_parents(&replies),
            [("r1", "c1"), ("g2", "r1"), ("r3", "c1")]
        );
    }

    #[tokio::test]
    async fn get_comment_reply_tree_lists_none_when_the_only_reply_is_deleted_while_read() {
        let server = wiremock::MockServer::start().await;
        mount_footer_children(&server, &[("c1", serde_json::json!([edited("r1")]))], 2).await;
        let gone = serde_json::json!({});
        let version = "footer-comments/r1/versions/1";
        mount_v2_get(&server, version, 404, gone.clone(), 1).await;
        mount_v2_get(&server, "footer-comments/r1", 404, gone, 1).await;
        let comment = serde_json::json!({"id": "c1"});
        mount_v2_get(&server, "footer-comments/c1", 200, comment, 1).await;

        let (replies, more) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
            .await
            .unwrap();
        assert!(replies.is_empty() && !more);
    }

    #[tokio::test]
    async fn get_comment_reply_tree_keeps_a_failed_version_read_of_a_reply_not_gone() {
        // The failure is of g1's version, and must not be taken to mean that
        // r1, whose replies were being listed, is gone.
        for (version, reads) in [(404, 1), (400, 1), (403, 0)] {
            let server = wiremock::MockServer::start().await;
            mount_footer_children(
                &server,
                &[
                    ("c1", serde_json::json!([{"id": "r1"}])),
                    ("r1", serde_json::json!([edited("g1")])),
                ],
                1,
            )
            .await;
            let route = "footer-comments/g1/versions/1";
            mount_v2_get(&server, route, version, invalid_input(), 1).await;
            let g1 = serde_json::json!({"id": "g1"});
            mount_v2_get(&server, "footer-comments/g1", 200, g1, reads).await;
            // r1 is read to check on it only after a 400 or a 404.
            let r1 = serde_json::json!({"id": "r1"});
            mount_v2_get(&server, "footer-comments/r1", 200, r1, reads).await;

            let err = mock_confluence_api(&server)
                .get_comment_reply_tree("c1", CommentKind::Footer, 0, 0)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(&format!("HTTP {version}")), "{err}");
        }
    }

    #[tokio::test]
    async fn get_page_comments_leaves_out_a_comment_deleted_before_its_first_version_is_read() {
        let server = wiremock::MockServer::start().await;
        let listing = serde_json::json!({"results": [edited("c1"), {"id": "c2"}]});
        mount_v2_get(&server, "pages/12345/footer-comments", 200, listing, 2).await;
        let gone = serde_json::json!({});
        let version = "footer-comments/c1/versions/1";
        mount_v2_get(&server, version, 404, gone.clone(), 1).await;
        mount_v2_get(&server, "footer-comments/c1", 404, gone, 1).await;

        let api = mock_confluence_api(&server);
        let (listed, warned) = warnings::collect(api.get_page_comments("12345")).await;
        let comments = listed.unwrap();
        let ids: Vec<&str> = comments.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["c2"]);
        assert_eq!(
            warned,
            ["comment c1 was deleted while the comments were read, so it is left out"]
        );
    }

    /// Losing sight of the page answers as a deleted comment does.
    #[tokio::test]
    async fn get_page_comments_fails_when_the_page_can_no_longer_be_read() {
        let server = wiremock::MockServer::start().await;
        let route = "/wiki/api/v2/pages/12345/footer-comments";
        let listing = serde_json::json!({"results": [edited("c1")]});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(listing))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        // Read again, it is not found.
        let gone = serde_json::json!({});
        mount_v2_get(&server, "pages/12345/footer-comments", 404, gone.clone(), 1).await;
        let version = "footer-comments/c1/versions/1";
        mount_v2_get(&server, version, 404, gone.clone(), 1).await;
        mount_v2_get(&server, "footer-comments/c1", 404, gone, 1).await;

        let err = mock_confluence_api(&server)
            .get_page_comments("12345")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
    }

    #[tokio::test]
    async fn get_comment_reply_tree_lists_a_repeated_direct_reply_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/c1/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "r1"}, {"id": "r1"}]})),
            )
            .mount(&server)
            .await;

        let (replies, _) = mock_confluence_api(&server)
            .get_comment_reply_tree("c1", CommentKind::Inline, 0, 0)
            .await
            .unwrap();
        assert_eq!(ids_and_parents(&replies), [("r1", "c1")]);
    }

    #[test]
    fn confluence_page_response_deserialization() {
        let json = r#"{
            "id": "12345",
            "title": "Test Page",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 3},
            "body": {
                "atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                }
            },
            "parentId": "11111"
        }"#;
        let page: ConfluencePageResponse = serde_json::from_str(json).unwrap();
        assert_eq!(page.id, "12345");
        assert_eq!(page.title, "Test Page");
        assert_eq!(page.status, "current");
        assert_eq!(page.space_id, "98765");
        assert_eq!(page.version.unwrap().number, 3);
        assert_eq!(page.parent_id.as_deref(), Some("11111"));

        let body = page.body.unwrap();
        let atlas_doc = body.atlas_doc_format.unwrap();
        let adf: serde_json::Value = serde_json::from_str(&atlas_doc.value).unwrap();
        assert_eq!(adf["version"], 1);
        assert_eq!(adf["type"], "doc");
    }

    #[test]
    fn confluence_page_response_minimal() {
        let json = r#"{
            "id": "99",
            "title": "Minimal",
            "status": "draft",
            "spaceId": "1"
        }"#;
        let page: ConfluencePageResponse = serde_json::from_str(json).unwrap();
        assert_eq!(page.id, "99");
        assert!(page.version.is_none());
        assert!(page.body.is_none());
        assert!(page.parent_id.is_none());
    }

    #[test]
    fn confluence_update_request_serialization() {
        let req = ConfluenceUpdateRequest {
            id: "12345".to_string(),
            status: "current".to_string(),
            title: "Updated Title".to_string(),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: r#"{"version":1,"type":"doc","content":[]}"#.to_string(),
            },
            version: ConfluenceUpdateVersion {
                number: 4,
                message: None,
            },
            owner_id: None,
        };

        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("ownerId").is_none(), "{json}");
        assert_eq!(json["id"], "12345");
        assert_eq!(json["status"], "current");
        assert_eq!(json["title"], "Updated Title");
        assert_eq!(json["body"]["representation"], "atlas_doc_format");
        assert_eq!(json["version"]["number"], 4);
    }

    #[test]
    fn confluence_update_version_with_message() {
        let req = ConfluenceUpdateRequest {
            id: "1".to_string(),
            status: "current".to_string(),
            title: "T".to_string(),
            body: ConfluenceUpdateBody {
                representation: "atlas_doc_format".to_string(),
                value: "{}".to_string(),
            },
            version: ConfluenceUpdateVersion {
                number: 2,
                message: Some("Updated via API".to_string()),
            },
            owner_id: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["version"]["message"], "Updated via API");
    }

    #[test]
    fn confluence_space_response_deserialization() {
        let json = r#"{"key": "ENG"}"#;
        let space: ConfluenceSpaceResponse = serde_json::from_str(json).unwrap();
        assert_eq!(space.key, "ENG");
    }

    /// Builds a small ADF document containing `expand` nested inside `panel`,
    /// which violates Confluence's content model and should trigger the
    /// HTTP-500 diagnosis path. The validator emits a single violation at
    /// path `/0/0` (`expand` is the first child of the first top-level node).
    fn adf_with_panel_expand() -> AdfDocument {
        use crate::atlassian::adf::AdfNode;
        AdfDocument {
            version: 1,
            doc_type: "doc".to_string(),
            content: vec![AdfNode {
                node_type: "panel".to_string(),
                attrs: Some(serde_json::json!({"panelType": "info"})),
                content: Some(vec![AdfNode {
                    node_type: "expand".to_string(),
                    attrs: Some(serde_json::json!({"title": "details"})),
                    content: Some(vec![AdfNode::paragraph(vec![AdfNode::text("x")])]),
                    text: None,
                    marks: None,
                    local_id: None,
                    parameters: None,
                }]),
                text: None,
                marks: None,
                local_id: None,
                parameters: None,
            }],
        }
    }

    /// Helper to set up a wiremock server with the Confluence page and space endpoints.
    async fn setup_confluence_mock() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;

        let page_json = serde_json::json!({
            "id": "12345",
            "title": "Test Page",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 3},
            "body": {
                "atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Hello\"}]}]}"
                }
            },
            "parentId": "11111"
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&page_json))
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        (server, api)
    }

    #[tokio::test]
    async fn get_content_success() {
        use crate::atlassian::api::{AtlassianApi, ContentMetadata};

        let (_server, api) = setup_confluence_mock().await;
        let item = api.get_content("12345").await.unwrap();

        assert_eq!(item.id, "12345");
        assert_eq!(item.title, "Test Page");
        assert!(item.body_adf.is_some());
        match &item.metadata {
            ContentMetadata::Confluence {
                content_type,
                space_key,
                status,
                version,
                parent_id,
                live_doc,
            } => {
                assert!(!live_doc);
                assert_eq!(*content_type, ConfluenceContentType::Page);
                assert_eq!(space_key, "ENG");
                assert_eq!(status.as_deref(), Some("current"));
                assert_eq!(*version, Some(3));
                assert_eq!(parent_id.as_deref(), Some("11111"));
            }
            ContentMetadata::Jira { .. } => panic!("Expected Confluence metadata"),
        }
    }

    #[tokio::test]
    async fn get_content_api_error() {
        use crate::atlassian::api::AtlassianApi;

        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_content("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_content_no_body() {
        use crate::atlassian::api::AtlassianApi;

        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/55555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "55555",
                    "title": "No Body",
                    "status": "draft",
                    "spaceId": "11111"
                })),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/11111"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "DEV"})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let item = api.get_content("55555").await.unwrap();
        assert!(item.body_adf.is_none());
    }

    #[tokio::test]
    async fn update_content_success() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let adf = ValidatedAdfDocument::empty();
        let result = api
            .update_content("12345", &adf, Some("New Title"), None)
            .await;
        assert!(result.is_ok());
    }

    /// Sends an update of the mock page (at version 3) based on
    /// `base_version`, answering any update with `response`.
    async fn update_based_on(
        base_version: Option<u32>,
        response: wiremock::ResponseTemplate,
    ) -> (Result<Option<u32>>, Vec<serde_json::Value>) {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(response)
            .mount(&server)
            .await;
        let result = api
            .update_content("12345", &ValidatedAdfDocument::empty(), None, base_version)
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        (result, sent)
    }

    #[tokio::test]
    async fn update_content_follows_the_base_version() {
        for base_version in [Some(3), None] {
            let (result, sent) =
                update_based_on(base_version, wiremock::ResponseTemplate::new(200)).await;
            result.unwrap();
            assert_eq!(sent[0]["version"]["number"], 4);
        }
    }

    #[tokio::test]
    async fn update_content_reports_the_version_confluence_kept() {
        // Issue rust-works/jiraiya#596: sent as version 4, over version 3.
        let held = |number: u32| {
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"version": {"number": number}}))
        };
        for (response, kept) in [
            (held(3), Some(3)),
            (held(4), None),
            // An answer that does not say leaves the update done.
            (
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                None,
            ),
            (wiremock::ResponseTemplate::new(200), None),
        ] {
            let (result, sent) = update_based_on(Some(3), response).await;
            assert_eq!(result.unwrap(), kept);
            assert_eq!(sent.len(), 1);
        }
    }

    #[tokio::test]
    async fn update_content_from_a_stale_version_sends_nothing() {
        let (result, sent) = update_based_on(Some(2), wiremock::ResponseTemplate::new(200)).await;
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::VersionConflict {
                based_on: 2,
                current: Some(3),
                ..
            })
        ));
        assert!(error.to_string().contains("now at version 3"), "{error}");
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn update_content_reports_a_rejected_version_as_a_conflict() {
        // The response Confluence gives when the page changed between the read
        // and the update.
        let (result, _) = update_based_on(
            Some(3),
            wiremock::ResponseTemplate::new(409).set_body_string(
                r#"{"errors":[{"status":409,"code":"CONFLICT","title":"Version must be incremented when updating a page. Current Version: [4]. Provided version: [4]"}]}"#,
            ),
        )
        .await;
        let message = result.unwrap_err().to_string();
        assert!(message.starts_with("Version conflict"), "{message}");
        assert!(message.contains("changed after version 3"), "{message}");
    }

    #[tokio::test]
    async fn update_content_keeps_other_conflicts_as_api_errors() {
        let (result, _) = update_based_on(
            None,
            wiremock::ResponseTemplate::new(409).set_body_string("something else"),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("HTTP 409"));
    }

    /// Mounts the lookup of space `id`'s key.
    async fn mount_space(server: &wiremock::MockServer, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/spaces/{id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "key": "ENG" })),
            )
            .mount(server)
            .await;
    }

    /// Updates a page in `status` at version 1, based on that version.
    async fn update_page_in(status: &str) -> (Result<Option<u32>>, Vec<serde_json::Value>) {
        use crate::atlassian::api::AtlassianApi;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Test Page",
                    "status": status,
                    "spaceId": "98765",
                    "version": {"number": 1}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        mount_space(&server, "98765").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = ConfluenceApi::new(client)
            .update_content("12345", &ValidatedAdfDocument::empty(), None, Some(1))
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        (result, sent)
    }

    #[tokio::test]
    async fn update_content_keeps_a_draft_a_draft() {
        let (result, sent) = update_page_in("draft").await;
        result.unwrap();
        assert_eq!(sent[0]["status"], "draft");
        assert_eq!(sent[0]["version"]["number"], 1);
        assert_eq!(sent[0]["title"], "Test Page");
    }

    #[tokio::test]
    async fn update_content_sends_nothing_to_a_trashed_or_archived_page() {
        for status in ["trashed", "archived"] {
            let (result, sent) = update_page_in(status).await;
            let error = result.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::PageNotWritable { .. })
            ));
            assert!(sent.is_empty(), "{status}");
        }
    }

    #[tokio::test]
    async fn update_content_api_error() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let adf = ValidatedAdfDocument::empty();
        let err = api
            .update_content("12345", &adf, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn update_content_500_with_panel_expand_diagnoses() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string(
                "{\"errors\":[{\"status\":500,\"code\":\"INTERNAL_SERVER_ERROR\"}]}",
            ))
            .mount(&server)
            .await;

        let adf = ValidatedAdfDocument::trust(adf_with_panel_expand());
        let err = api
            .update_content("12345", &adf, None, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Confluence API returned HTTP 500 (Internal Server Error)"),
            "missing 500 header in: {msg}"
        );
        assert!(
            msg.contains("Diagnosis:"),
            "missing Diagnosis line in: {msg}"
        );
        assert!(msg.contains("`expand`"), "missing child name in: {msg}");
        assert!(msg.contains("`panel`"), "missing parent name in: {msg}");
        assert!(msg.contains("Hint:"), "missing Hint line in: {msg}");
        assert!(
            !msg.contains("INTERNAL_SERVER_ERROR"),
            "raw response body should not be in user-facing message: {msg}"
        );
    }

    #[tokio::test]
    async fn update_content_500_without_violation_falls_back() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(500).set_body_string("Internal Server Error"),
            )
            .mount(&server)
            .await;

        // Empty (well-formed) document — no schema violations to surface.
        let adf = ValidatedAdfDocument::empty();
        let err = api
            .update_content("12345", &adf, None, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("HTTP 500"), "missing status in: {msg}");
        assert!(
            msg.contains("Internal Server Error"),
            "fallback should include raw body: {msg}"
        );
        assert!(
            !msg.contains("Diagnosis:"),
            "fallback should not include diagnosis: {msg}"
        );
    }

    #[tokio::test]
    async fn verify_auth_success() {
        use crate::atlassian::api::AtlassianApi;

        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user/current"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayName": "Alice",
                    "accountId": "abc123"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let name = api.verify_auth().await.unwrap();
        assert_eq!(name, "Alice");
    }

    #[tokio::test]
    async fn resolve_space_id_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let id = api.resolve_space_id("ENG").await.unwrap();
        assert_eq!(id, "98765");
    }

    #[tokio::test]
    async fn resolve_space_id_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.resolve_space_id("NOPE").await.unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn resolve_space_id_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.resolve_space_id("ENG").await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn resolve_space_id_rejects_a_blank_key_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for key in ["", "  "] {
            let err = api.resolve_space_id(key).await.unwrap_err();
            assert_eq!(err.to_string(), "Space key must not be empty");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_spaces_trims_keys_and_drops_blank_ones() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG,DEV"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param_is_missing("keys"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        api.list_spaces(&["ENG", " DEV ", ""], None, None, None, 25)
            .await
            .unwrap();
        api.list_spaces(&[" "], None, None, None, 25).await.unwrap();
    }

    #[tokio::test]
    async fn list_spaces_no_filters_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("limit", "25"))
            .and(wiremock::matchers::query_param_is_missing("keys"))
            .and(wiremock::matchers::query_param_is_missing("type"))
            .and(wiremock::matchers::query_param_is_missing("status"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "100",
                            "key": "ENG",
                            "name": "Engineering",
                            "type": "global",
                            "status": "current",
                            "homepageId": "200"
                        },
                        {
                            "id": "101",
                            "key": "OPS",
                            "name": "Operations",
                            "type": "global",
                            "status": "archived"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api.list_spaces(&[], None, None, None, 25).await.unwrap();
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].id, "100");
        assert_eq!(page.results[0].key, "ENG");
        assert_eq!(page.results[0].name, "Engineering");
        assert_eq!(page.results[0].type_, "global");
        assert_eq!(page.results[0].status, "current");
        assert_eq!(page.results[0].homepage_id.as_deref(), Some("200"));
        assert_eq!(page.results[1].status, "archived");
        assert!(page.results[1].homepage_id.is_none());
        assert!(page.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_spaces_with_keys_filter() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG,DEV"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_spaces(&["ENG", "DEV"], None, None, None, 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn list_spaces_with_type_and_status() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("type", "global"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_spaces(&[], Some("global"), Some("archived"), None, 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn list_spaces_keys_combined_with_type() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .and(wiremock::matchers::query_param("type", "knowledge_base"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_spaces(&["ENG"], Some("knowledge_base"), None, None, 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn list_spaces_pagination_round_trip() {
        let server = wiremock::MockServer::start().await;

        // First page returns a _links.next pointing to cursor=PAGE2.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "1", "key": "A", "name": "A",
                        "type": "global", "status": "current"
                    }],
                    "_links": {"next": "/wiki/api/v2/spaces?cursor=PAGE2&limit=25"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        // Second page (cursor=PAGE2) returns the next batch with no further next.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("cursor", "PAGE2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "2", "key": "B", "name": "B",
                        "type": "global", "status": "current"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        let first = api.list_spaces(&[], None, None, None, 25).await.unwrap();
        assert_eq!(first.next_cursor.as_deref(), Some("PAGE2"));

        let second = api
            .list_spaces(&[], None, None, Some("PAGE2"), 25)
            .await
            .unwrap();
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].id, "2");
        assert!(second.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_spaces_homepage_id_absent() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "1", "key": "A", "name": "A",
                        "type": "global", "status": "current"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api.list_spaces(&[], None, None, None, 25).await.unwrap();
        assert!(page.results[0].homepage_id.is_none());
    }

    #[tokio::test]
    async fn list_spaces_api_error_403() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .list_spaces(&[], None, None, None, 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn list_space_pages_no_filters_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("limit", "25"))
            .and(wiremock::matchers::query_param_is_missing("status"))
            .and(wiremock::matchers::query_param_is_missing("sort"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "777",
                            "title": "Home",
                            "status": "current",
                            "parentId": null,
                            "authorId": "u1",
                            "createdAt": "2024-01-02T03:04:05Z"
                        },
                        {
                            "id": "888",
                            "title": "Other",
                            "status": "current",
                            "parentId": "777",
                            "authorId": "u2",
                            "createdAt": "2024-02-02T03:04:05Z"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_space_pages("98765", None, None, None, 25)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].id, "777");
        assert_eq!(page.results[0].title, "Home");
        assert_eq!(page.results[0].status, "current");
        assert!(page.results[0].parent_id.is_none());
        assert_eq!(page.results[0].author_id.as_deref(), Some("u1"));
        assert_eq!(
            page.results[0].created_at.as_deref(),
            Some("2024-01-02T03:04:05Z")
        );
        assert_eq!(page.results[1].parent_id.as_deref(), Some("777"));
        assert!(page.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_space_pages_with_status_and_sort() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .and(wiremock::matchers::query_param("sort", "-created-date"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_space_pages("98765", Some("archived"), Some("-created-date"), None, 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn list_space_pages_pagination_round_trip() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "1", "title": "A", "status": "current"
                    }],
                    "_links": {
                        "next": "/wiki/api/v2/spaces/98765/pages?cursor=PAGE2&limit=25"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("cursor", "PAGE2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "2", "title": "B", "status": "current"
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        let first = api
            .list_space_pages("98765", None, None, None, 25)
            .await
            .unwrap();
        assert_eq!(first.next_cursor.as_deref(), Some("PAGE2"));

        let second = api
            .list_space_pages("98765", None, None, Some("PAGE2"), 25)
            .await
            .unwrap();
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].id, "2");
        assert!(second.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_space_pages_missing_optional_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "title": "Bare"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_space_pages("98765", None, None, None, 25)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.results[0].id, "1");
        assert_eq!(page.results[0].status, "");
        assert!(page.results[0].parent_id.is_none());
        assert!(page.results[0].author_id.is_none());
        assert!(page.results[0].created_at.is_none());
    }

    #[tokio::test]
    async fn list_space_pages_api_error_404() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/99999/pages"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .list_space_pages("99999", None, None, None, 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn list_space_pages_parse_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("not json"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .list_space_pages("98765", None, None, None, 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to parse"));
    }

    /// Exercises the transport-failure Err branch of `get_json().await?` —
    /// covers the `.context("Failed to list Confluence space pages")?`
    /// propagation when the HTTP request itself can't reach the server.
    /// Uses the reserved `127.0.0.1:1` address (the same trick the dispatch
    /// tests use to provoke connection refused).
    #[tokio::test]
    async fn list_space_pages_transport_error() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .list_space_pages("98765", None, None, None, 25)
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to list Confluence space pages"));
    }

    #[tokio::test]
    async fn create_page_success() {
        let server = wiremock::MockServer::start().await;

        // Space lookup
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        // Create page
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let id = api
            .create_page("ENG", "New Page", &adf, None, PageStatus::Current)
            .await
            .unwrap();
        assert_eq!(id, "54321");
    }

    #[tokio::test]
    async fn create_page_as_a_draft() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"status": "draft", "title": "Draft"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let id = ConfluenceApi::new(client)
            .create_page(
                "ENG",
                "Draft",
                &ValidatedAdfDocument::empty(),
                None,
                PageStatus::Draft,
            )
            .await
            .unwrap();
        assert_eq!(id, "54321");
    }

    #[tokio::test]
    async fn create_page_with_parent() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54322"})),
            )
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let id = api
            .create_page(
                "ENG",
                "Child Page",
                &adf,
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap();
        assert_eq!(id, "54322");
    }

    #[tokio::test]
    async fn create_content_sends_what_it_is_created_as() {
        // rust-works/jiraiya#764
        let ordinary = NewContentOptions::default();
        for (options, query, subtype) in [
            (ordinary, None, None),
            (
                NewContentOptions {
                    private: true,
                    ..ordinary
                },
                Some("private=true"),
                None,
            ),
            (
                NewContentOptions {
                    root_level: true,
                    ..ordinary
                },
                Some("root-level=true"),
                None,
            ),
            (
                NewContentOptions {
                    live_doc: true,
                    ..ordinary
                },
                None,
                Some("live"),
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
                )
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "54322"})),
                )
                .mount(&server)
                .await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            ConfluenceApi::new(client)
                .create_content_with(
                    ConfluenceContentType::Page,
                    "ENG",
                    "T",
                    &ValidatedAdfDocument::empty(),
                    None,
                    PageStatus::Current,
                    options,
                )
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            let post = requests
                .iter()
                .find(|r| r.method.as_str() == "POST")
                .unwrap();
            assert_eq!(post.url.query(), query);
            let body: serde_json::Value = post.body_json().unwrap();
            assert_eq!(
                body.get("subtype").and_then(serde_json::Value::as_str),
                subtype,
                "{body}"
            );
            assert!(body.get("parentId").is_none(), "{body}");
        }
    }

    #[tokio::test]
    async fn create_content_refuses_a_parent_at_the_root_level_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let error = ConfluenceApi::new(client)
            .create_content_with(
                ConfluenceContentType::Page,
                "ENG",
                "T",
                &ValidatedAdfDocument::empty(),
                Some("11111"),
                PageStatus::Current,
                NewContentOptions {
                    root_level: true,
                    ..NewContentOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("has no parent"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_page_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let err = api
            .create_page("ENG", "Fail", &adf, None, PageStatus::Current)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn create_page_500_with_panel_expand_diagnoses() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(500).set_body_string("Internal Server Error"),
            )
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::trust(adf_with_panel_expand());
        let err = api
            .create_page("ENG", "Bad", &adf, None, PageStatus::Current)
            .await
            .unwrap_err();
        // The diagnosis is under what is said of a create answered 500.
        let msg = format!("{err:#}");
        assert!(msg.contains("HTTP 500"), "missing status in: {msg}");
        assert!(
            msg.contains("Diagnosis:"),
            "missing Diagnosis line in: {msg}"
        );
        assert!(msg.contains("`expand`"), "missing child name in: {msg}");
        assert!(msg.contains("`panel`"), "missing parent name in: {msg}");
        assert!(msg.contains("Hint:"), "missing Hint line in: {msg}");
    }

    /// Mounts `GET /wiki/api/v2/pages/{id}` answering with `status`, and a
    /// `DELETE` of it that succeeds, and returns the API.
    async fn delete_site(id: &str, status: &str) -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let path = format!("/wiki/api/v2/pages/{id}");
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path.clone()))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": id, "status": status})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// The query of each `DELETE` the server received, in order.
    async fn deletes(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.query().unwrap_or("").to_string())
            .collect()
    }

    #[tokio::test]
    async fn plan_removal_reads_the_parent_with_the_status() {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        for (id, parent_id, parent_type) in [
            ("1", Some("100"), Some("folder")),
            // A parent of a type Confluence does not name.
            ("2", Some("200"), None),
            ("3", None, None),
        ] {
            wiremock::Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/pages/{id}")))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": id, "status": "current",
                        "parentId": parent_id, "parentType": parent_type,
                    }),
                ))
                .mount(&server)
                .await;
        }
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        for (id, expected) in [("1", Some("folder 100")), ("2", Some("200")), ("3", None)] {
            let (removal, parent) = api
                .plan_removal(ConfluenceContentType::Page, id, false, false)
                .await
                .unwrap();
            assert_eq!(removal, ContentRemoval::Trash);
            assert_eq!(parent.map(|p| p.to_string()).as_deref(), expected, "{id}");
        }
    }

    #[test]
    fn only_a_move_to_the_trash_from_under_a_parent_notes_it() {
        let parent = ContentParent {
            id: "100".to_string(),
            content_type: Some("page".to_string()),
        };
        assert_eq!(
            former_parent_note(ContentRemoval::Trash, Some(&parent)).as_deref(),
            Some(
                "It was under page 100; a restore from the trash puts it under the space's home \
                 page."
            )
        );
        assert_eq!(former_parent_note(ContentRemoval::Trash, None), None);
        for removal in [
            ContentRemoval::TrashThenPurge,
            ContentRemoval::Purge,
            ContentRemoval::Discard,
        ] {
            assert_eq!(former_parent_note(removal, Some(&parent)), None);
        }
    }

    #[tokio::test]
    async fn delete_page_success() {
        let (server, api) = delete_site("12345", "current").await;
        api.delete_page("12345", false).await.unwrap();
        assert_eq!(deletes(&server).await, [""]);
    }

    #[tokio::test]
    async fn delete_page_with_purge_trashes_then_purges_a_current_page() {
        // Issue #88: the v2 API purges only a page already in the trash.
        let (server, api) = delete_site("12345", "current").await;
        api.delete_page("12345", true).await.unwrap();
        assert_eq!(deletes(&server).await, ["", "purge=true"]);
    }

    #[tokio::test]
    async fn delete_page_with_purge_purges_a_trashed_page() {
        let (server, api) = delete_site("12345", "trashed").await;
        api.delete_page("12345", true).await.unwrap();
        assert_eq!(deletes(&server).await, ["purge=true"]);
    }

    #[tokio::test]
    async fn delete_page_without_purge_refuses_a_trashed_page() {
        let (server, api) = delete_site("12345", "trashed").await;
        let err = api.delete_page("12345", false).await.unwrap_err();
        assert!(err.to_string().contains("already in the trash"), "{err}");
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_page_refuses_a_draft() {
        // Issue #88: a draft was sent a plain DELETE, which the v2 API does
        // not apply to a draft. Deleting one is permanent, so it is refused.
        for purge in [false, true] {
            let (server, api) = delete_site("12345", "draft").await;
            let err = api.delete_page("12345", purge).await.unwrap_err();
            assert!(err.to_string().contains("never been published"), "{err}");
            assert!(deletes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn delete_page_trashes_an_archived_page() {
        let (server, api) = delete_site("12345", "archived").await;
        api.delete_page("12345", false).await.unwrap();
        assert_eq!(deletes(&server).await, [""]);
    }

    /// rust-works/jiraiya#625: cancelled during the move to the trash, a
    /// delete with purge leaves the page there, and names its former parent.
    #[tokio::test]
    async fn a_delete_with_purge_cancelled_after_the_trash_does_not_purge() {
        use crate::atlassian::interrupt::test_support::CancelOnRequest;
        use crate::atlassian::interrupt::{self, Cancelled};

        let server = wiremock::MockServer::start().await;
        let token = tokio_util::sync::CancellationToken::new();
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: wiremock::ResponseTemplate::new(204),
            })
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let parent = ContentParent {
            id: "456".to_string(),
            content_type: Some("page".to_string()),
        };
        let removal = api.send_removal(
            ConfluenceContentType::Page,
            "12345",
            ContentRemoval::TrashThenPurge,
            Some(&parent),
        );

        let error = interrupt::scope(token, removal).await.unwrap_err();

        assert_eq!(
            error.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled, so jiraiya sent no further request: Page 12345 was \
             moved to the trash and not purged. It was under page 456; a restore from the trash \
             puts it under the space's home page."
        );
        assert_eq!(deletes(&server).await, [""]);
    }

    /// A move to the trash alone is sent, as other changes of one request are
    /// (rust-works/jiraiya#625).
    #[tokio::test]
    async fn a_cancelled_move_to_the_trash_is_still_sent() {
        use crate::atlassian::interrupt::{self, test_support::cancelled};

        let (server, api) = delete_site("12345", "current").await;
        let sent = api.send_removal(
            ConfluenceContentType::Page,
            "12345",
            ContentRemoval::Trash,
            None,
        );
        interrupt::scope(cancelled(), sent).await.unwrap();
        assert_eq!(deletes(&server).await, [""]);
    }

    /// rust-works/jiraiya#661: a purge or discard is one request, but nothing
    /// brings the content back, so a cancelled one is not sent.
    #[tokio::test]
    async fn a_cancelled_purge_or_discard_is_not_sent() {
        use crate::atlassian::interrupt::{self, test_support::cancelled, Cancelled};

        for (content_type, removal, expected) in [
            (
                ConfluenceContentType::Page,
                ContentRemoval::Purge,
                "Page 12345 was not purged and is still in the trash",
            ),
            (
                ConfluenceContentType::BlogPost,
                ContentRemoval::Purge,
                "Blog post 12345 was not purged and is still in the trash",
            ),
            (
                ConfluenceContentType::Page,
                ContentRemoval::Discard,
                "Page 12345 was not discarded and is still a draft",
            ),
            (
                ConfluenceContentType::BlogPost,
                ContentRemoval::Discard,
                "Blog post 12345 was not discarded and is still a draft",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
            let sent = api.send_removal(content_type, "12345", removal, None);

            let error = interrupt::scope(cancelled(), sent).await.unwrap_err();

            assert_eq!(
                error.downcast::<Cancelled>().unwrap().0,
                format!("The request was cancelled before anything was submitted: {expected}")
            );
            assert!(requests_of(&server).await.is_empty(), "{expected}");
        }
    }

    /// rust-works/jiraiya#710: with an OAuth login, the token may be
    /// refreshed after a delete's check for a cancel and before its first
    /// send. A cancel that arrives then still leaves a permanent delete
    /// unsent.
    mod cancelled_during_a_refresh {
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        use super::{ConfluenceApi, ContentRemoval};
        use crate::atlassian::confluence_api::OnReplies;
        use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
        use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
        use crate::test_support::oauth_site::{gateway_path, OAuthSite};

        /// A token with this long to live is refreshed before it is sent.
        const EXPIRING: i64 = 5;

        /// A site that accepts every `DELETE`.
        async fn site() -> (OAuthSite, ConfluenceApi) {
            let (site, client) = OAuthSite::start(EXPIRING).await;
            Mock::given(method("DELETE"))
                .respond_with(ResponseTemplate::new(204))
                .mount(&site.server)
                .await;
            let api = ConfluenceApi::new(client);
            (site, api)
        }

        #[tokio::test]
        async fn a_purge_or_discard_is_not_sent() {
            use ConfluenceContentType::{BlogPost, Page};
            for (content_type, removal, expected) in [
                (
                    Page,
                    ContentRemoval::Purge,
                    "Page 12345 was not purged and is still in the trash",
                ),
                (
                    BlogPost,
                    ContentRemoval::Purge,
                    "Blog post 12345 was not purged and is still in the trash",
                ),
                (
                    Page,
                    ContentRemoval::Discard,
                    "Page 12345 was not discarded and is still a draft",
                ),
                (
                    BlogPost,
                    ContentRemoval::Discard,
                    "Blog post 12345 was not discarded and is still a draft",
                ),
            ] {
                let (site, api) = site().await;
                let token = CancellationToken::new();
                site.cancel_during_refresh(&token).await;
                let sent = api.send_removal(content_type, "12345", removal, None);

                let result = interrupt::scope(token, sent).await;

                assert_eq!(site.writes().await, [""; 0], "{expected}");
                assert_eq!(
                    result.unwrap_err().downcast::<Cancelled>().unwrap().0,
                    format!("{NOTHING_SUBMITTED}: {expected}")
                );
            }
        }

        #[tokio::test]
        async fn a_move_to_the_trash_before_a_purge_is_not_sent() {
            let (site, api) = site().await;
            let token = CancellationToken::new();
            site.cancel_during_refresh(&token).await;
            let sent = api.send_removal(
                ConfluenceContentType::Page,
                "12345",
                ContentRemoval::TrashThenPurge,
                None,
            );

            let result = interrupt::scope(token, sent).await;

            assert_eq!(site.writes().await, [""; 0]);
            assert_eq!(
                result.unwrap_err().downcast::<Cancelled>().unwrap().0,
                NOTHING_SUBMITTED
            );
        }

        #[tokio::test]
        async fn a_purge_that_follows_the_move_to_the_trash_is_not_sent() {
            let (site, api) = site().await;
            let token = CancellationToken::new();
            site.short_refreshes(1).await;
            site.cancel_during_refresh(&token).await;
            let sent = api.send_removal(
                ConfluenceContentType::Page,
                "12345",
                ContentRemoval::TrashThenPurge,
                None,
            );

            let result = interrupt::scope(token, sent).await;

            assert_eq!(site.writes().await, ["DELETE "]);
            assert_eq!(
                result.unwrap_err().downcast::<Cancelled>().unwrap().0,
                "The request was cancelled, so jiraiya sent no further request: Page 12345 was \
                 moved to the trash and not purged"
            );
        }

        #[tokio::test]
        async fn an_attachment_is_not_purged() {
            for (removal, refreshes, writes, expected) in [
                (
                    ContentRemoval::Purge,
                    0,
                    &[][..],
                    "The request was cancelled before anything was submitted: Attachment att7 \
                     was not purged and is still in the trash",
                ),
                (
                    ContentRemoval::TrashThenPurge,
                    1,
                    &["DELETE "][..],
                    "The request was cancelled, so jiraiya sent no further request: Attachment \
                     att7 was moved to the trash and not purged",
                ),
            ] {
                let (site, api) = site().await;
                let token = CancellationToken::new();
                if refreshes > 0 {
                    site.short_refreshes(refreshes).await;
                }
                site.cancel_during_refresh(&token).await;
                let sent = api.send_attachment_removal("att7", removal);

                let result = interrupt::scope(token, sent).await;

                assert_eq!(site.writes().await, writes, "{expected}");
                assert_eq!(
                    result.unwrap_err().downcast::<Cancelled>().unwrap().0,
                    expected
                );
            }
        }

        #[tokio::test]
        async fn a_comment_is_not_deleted() {
            for (kind, segment) in [
                (CommentKind::Footer, "footer-comments"),
                (CommentKind::Inline, "inline-comments"),
            ] {
                let (site, api) = site().await;
                let comment = gateway_path("confluence", &format!("/wiki/api/v2/{segment}/987"));
                for (route, body) in [
                    (comment.clone(), serde_json::json!({"id": "987"})),
                    (
                        format!("{comment}/children"),
                        serde_json::json!({"results": []}),
                    ),
                ] {
                    Mock::given(method("GET"))
                        .and(path(route))
                        .respond_with(ResponseTemplate::new(200).set_body_json(body))
                        .expect(1)
                        .mount(&site.server)
                        .await;
                }
                let token = CancellationToken::new();
                // One refresh before each of the two reads; the cancel comes
                // during the one before the `DELETE`.
                site.short_refreshes(2).await;
                site.cancel_during_refresh(&token).await;
                let sent = api.delete_page_comment("987", kind, OnReplies::Refuse(None));

                let result = interrupt::scope(token, sent).await;

                assert_eq!(site.writes().await, [""; 0]);
                let detail = result.unwrap_err().downcast::<Cancelled>().unwrap().0;
                assert!(
                    detail.starts_with(NOTHING_SUBMITTED) && detail.ends_with("was not deleted"),
                    "{detail}"
                );
            }
        }

        /// A move to the trash can be undone, so it runs to its end, as a
        /// change of one request does.
        #[tokio::test]
        async fn a_move_to_the_trash_alone_is_still_sent() {
            let (site, api) = site().await;
            let token = CancellationToken::new();
            site.cancel_during_refresh(&token).await;
            let sent = api.send_removal(
                ConfluenceContentType::Page,
                "12345",
                ContentRemoval::Trash,
                None,
            );

            interrupt::scope(token, sent).await.unwrap();

            assert_eq!(site.writes().await, ["DELETE "]);
        }

        #[tokio::test]
        async fn a_purge_that_is_not_cancelled_is_sent_after_the_refresh() {
            let (site, api) = site().await;
            site.short_refreshes(1).await;
            let sent = api.send_removal(
                ConfluenceContentType::Page,
                "12345",
                ContentRemoval::Purge,
                None,
            );

            interrupt::scope(CancellationToken::new(), sent)
                .await
                .unwrap();

            assert_eq!(site.writes().await, ["DELETE purge=true"]);
        }
    }

    #[tokio::test]
    async fn a_failed_purge_after_the_trash_says_the_page_is_in_the_trash() {
        // The error keeps the parent, which the trash does not.
        for (parent, expected) in [
            (None, "Page 12345 was moved to the trash but not purged"),
            (
                Some("456"),
                "Page 12345 was moved to the trash but not purged. It was under page 456; a \
                 restore from the trash puts it under the space's home page.",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12345", "status": "current",
                        "parentId": parent, "parentType": parent.map(|_| "page"),
                    }),
                ))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param_is_missing("purge"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param("purge", "true"))
                .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("no"))
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let err = ConfluenceApi::new(client)
                .delete_page("12345", true)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), expected);
            assert!(format!("{err:#}").contains("403"), "{err:#}");
        }
    }

    #[test]
    fn a_removal_is_planned_from_the_status() {
        use ContentRemoval::{Discard, Purge, Trash, TrashThenPurge};
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let plan = |status, purge, draft| {
                ContentRemoval::plan(content_type, "1", status, purge, draft)
                    .map_err(|e| e.to_string())
            };
            let what = content_type.capitalized();
            for status in ["current", "archived"] {
                assert_eq!(plan(status, false, false), Ok(Trash));
                assert_eq!(plan(status, true, false), Ok(TrashThenPurge));
            }
            assert_eq!(plan("trashed", true, false), Ok(Purge));
            assert_eq!(
                plan("trashed", false, false),
                Err(format!(
                    "{what} 1 is already in the trash; pass --purge (MCP: `purge`) to delete it \
                     permanently"
                ))
            );
            for purge in [false, true] {
                let err = plan("draft", purge, false).unwrap_err();
                assert!(
                    err.starts_with(&format!(
                        "{what} 1 is a draft that has never been published, so it was not \
                         deleted: discard it with `--draft`"
                    )),
                    "{err}"
                );
            }
            assert_eq!(plan("draft", false, true), Ok(Discard));
            assert!(plan("draft", true, true)
                .unwrap_err()
                .contains("cannot be combined"));
            for status in ["current", "archived", "trashed"] {
                let err = plan(status, false, true).unwrap_err();
                assert!(err.starts_with(&format!("{what} 1 is ")), "{err}");
                assert!(err.contains("discarded"), "{err}");
            }
        }
    }

    #[test]
    fn a_removal_names_its_requests_and_outcome() {
        use ContentRemoval::{Discard, Purge, Trash, TrashThenPurge};
        assert_eq!(Trash.queries(), [None]);
        assert_eq!(TrashThenPurge.queries(), [None, Some("purge=true")]);
        assert_eq!(Purge.queries(), [Some("purge=true")]);
        assert_eq!(Discard.queries(), [Some("draft=true")]);
        assert_eq!(Trash.outcome(), "moved to the trash");
        assert!(TrashThenPurge.outcome().contains("then purged"));
        assert!(Purge.outcome().starts_with("purged from the trash"));
        assert!(Discard.outcome().starts_with("discarded"));
    }

    #[tokio::test]
    async fn delete_page_not_found_hints_permissions() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99999", "status": "current"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_page("99999", false).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found or insufficient permissions"));
        assert!(msg.contains("Space Settings"));
    }

    #[tokio::test]
    async fn delete_page_of_a_page_that_cannot_be_read() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_page("99999", false).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("not found or insufficient permissions"));
        assert!(deletes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_page_forbidden() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "12345", "status": "current"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_page("12345", false).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── move_page ──────────────────────────────────────────────────

    #[test]
    fn move_position_as_str() {
        assert_eq!(MovePosition::Append.as_str(), "append");
        assert_eq!(MovePosition::Before.as_str(), "before");
        assert_eq!(MovePosition::After.as_str(), "after");
    }

    /// Mounts `GET /wiki/rest/api/content/{id}?expand=space` for each
    /// `(id, space key)`, the space reads before and after a move.
    async fn mount_spaces(server: &wiremock::MockServer, spaces: &[(&str, &str)]) {
        for (id, key) in spaces {
            mount_content_space(server, id, key, None).await;
        }
    }

    /// Mounts one content space read, answered at most `times` times.
    async fn mount_content_space(
        server: &wiremock::MockServer,
        id: &str,
        key: &str,
        times: Option<u64>,
    ) {
        let mock = wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/{id}"
            )))
            .and(wiremock::matchers::query_param("expand", "space"))
            .and(wiremock::matchers::query_param("status", "any"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id, "type": "page", "status": "current",
                    "space": {"id": 1, "key": key, "name": key}
                })),
            );
        match times {
            Some(times) => mock.up_to_n_times(times).mount(server).await,
            None => mock.mount(server).await,
        }
    }

    /// Mounts the post-move page and ancestor fetches.
    async fn mount_ancestor_fetch(server: &wiremock::MockServer, id: &str, parent_id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Moved Page",
                    "status": "current",
                    "spaceId": "98765",
                    "parentId": parent_id
                })),
            )
            .mount(server)
            .await;
        mount_ancestors(server, id, &["10", parent_id]).await;
    }

    /// Mounts one page of `GET /wiki/api/v2/pages/{id}/ancestors`.
    async fn mount_ancestors(server: &wiremock::MockServer, id: &str, ancestors: &[&str]) {
        let results: Vec<_> = ancestors
            .iter()
            .map(|a| serde_json::json!({"id": a, "type": "page"}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/ancestors"
            )))
            .and(wiremock::matchers::query_param("limit", "250"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": results })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn ancestors_beyond_one_page_are_read_from_the_topmost() {
        let server = wiremock::MockServer::start().await;
        // The nearest 250 ancestors of page 1000, then the two above them.
        let nearest: Vec<String> = (100..350).map(|n| n.to_string()).collect();
        let nearest: Vec<&str> = nearest.iter().map(String::as_str).collect();
        mount_ancestors(&server, "1000", &nearest).await;
        mount_ancestors(&server, "100", &["1", "2"]).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ancestors = ConfluenceApi::new(client)
            .get_ancestor_ids("1000")
            .await
            .unwrap();
        assert_eq!(ancestors.len(), 252);
        assert_eq!(ancestors[..3], ["1", "2", "100"]);
        assert_eq!(ancestors.last().map(String::as_str), Some("349"));
    }

    #[tokio::test]
    async fn page_ancestors_beyond_one_page_are_read_from_a_folder_through_folders() {
        let server = wiremock::MockServer::start().await;
        // The nearest 250 ancestors of page 1000, folder 100 on top of them.
        let nearest: Vec<serde_json::Value> = (100..350)
            .map(|n| serde_json::json!({"id": n.to_string(), "type": "folder"}))
            .collect();
        for (path, results) in [
            ("/wiki/api/v2/pages/1000/ancestors", nearest),
            (
                "/wiki/api/v2/folders/100/ancestors",
                vec![serde_json::json!({"id": "1", "type": "page"})],
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "results": results })),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ancestors = ConfluenceApi::new(client)
            .get_ancestor_ids("1000")
            .await
            .unwrap();

        assert_eq!(ancestors.len(), 251);
        assert_eq!(ancestors[..2], ["1", "100"]);
    }

    #[tokio::test]
    async fn move_page_append_success() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_ancestor_fetch(&server, "12345", "456").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let moved = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap();
        assert_eq!(moved.id, "12345");
        assert_eq!(moved.title.as_deref(), Some("Moved Page"));
        assert_eq!(moved.parent_id.as_deref(), Some("456"));
        assert_eq!(
            moved.ancestors,
            Some(vec!["10".to_string(), "456".to_string()])
        );
        assert_eq!(moved.space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.previous_space_key, None);
        assert_eq!(moved.warning, None);
    }

    /// Mounts the move `PUT` of page 12345 to target 456, expected `times`
    /// times.
    async fn mount_move(server: &wiremock::MockServer, times: u64) {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn move_page_refuses_a_target_in_another_space_without_moving() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(&server, &[("12345", "ENG"), ("456", "OPS")]).await;
        mount_move(&server, 0).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = ConfluenceApi::new(client)
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(Some("pass --allow-cross-space")),
            )
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains("from space ENG to space OPS, the space of target 456"),
            "{msg}"
        );
        assert!(msg.contains("Nothing was moved."), "{msg}");
        assert!(
            msg.ends_with("To move it, pass --allow-cross-space."),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn move_page_moves_into_another_space_when_allowed_and_says_so() {
        let server = wiremock::MockServer::start().await;
        // The page is in ENG until it has moved, then in OPS.
        mount_content_space(&server, "12345", "ENG", Some(1)).await;
        // Allowed, the move does not need the target's space.
        mount_spaces(&server, &[("12345", "OPS")]).await;
        mount_move(&server, 1).await;
        mount_ancestor_fetch(&server, "12345", "456").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let moved = ConfluenceApi::new(client)
            .move_page("12345", "456", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        assert_eq!(moved.space_key.as_deref(), Some("OPS"));
        assert_eq!(moved.previous_space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.warning, None);
        let yaml = serde_norway::to_string(&moved).unwrap();
        assert!(
            yaml.contains("space_key: OPS\nprevious_space_key: ENG\n"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn move_page_within_a_space_when_allowed_reports_no_previous_space() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(&server, &[("12345", "ENG"), ("456", "ENG")]).await;
        mount_move(&server, 1).await;
        mount_ancestor_fetch(&server, "12345", "456").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let moved = ConfluenceApi::new(client)
            .move_page("12345", "456", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        assert_eq!(moved.space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.previous_space_key, None);
    }

    #[tokio::test]
    async fn move_page_does_not_move_when_a_space_cannot_be_read() {
        for (missing, named) in [("12345", "page or folder 12345"), ("456", "target 456")] {
            let server = wiremock::MockServer::start().await;
            let present = if missing == "456" { "12345" } else { "456" };
            mount_spaces(&server, &[(present, "ENG")]).await;
            mount_move(&server, 0).await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let err = ConfluenceApi::new(client)
                .move_page(
                    "12345",
                    "456",
                    MovePosition::Append,
                    CrossSpaceMove::Refuse(None),
                )
                .await
                .unwrap_err();

            let msg = format!("{err:#}");
            assert!(
                msg.starts_with(&format!(
                    "Move failed: {named} not found, or insufficient permissions to view \
                     it (HTTP 404). Nothing was moved."
                )),
                "{msg}"
            );
        }
    }

    #[tokio::test]
    async fn move_page_does_not_move_when_a_space_read_fails_otherwise() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(&server, &[("12345", "ENG")]).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/456"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        mount_move(&server, 0).await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let err = ConfluenceApi::new(client)
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("Failed to read the space of target 456; nothing was moved"),
            "{msg}"
        );
        assert!(msg.contains("500"), "{msg}");
    }

    #[tokio::test]
    async fn an_allowed_move_goes_ahead_when_the_page_space_cannot_be_read_first() {
        let server = wiremock::MockServer::start().await;
        // The read before the move fails; the one after it succeeds.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/12345"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_spaces(&server, &[("12345", "OPS")]).await;
        mount_move(&server, 1).await;
        mount_ancestor_fetch(&server, "12345", "456").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let moved = ConfluenceApi::new(client)
            .move_page("12345", "456", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        assert_eq!(moved.space_key.as_deref(), Some("OPS"));
        assert_eq!(moved.previous_space_key, None);
        let warning = moved.warning.unwrap();
        assert!(
            warning.starts_with(
                "Page 12345 was moved, but the space it was in could not be read beforehand"
            ),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn a_space_that_cannot_be_read_back_is_a_warning() {
        let server = wiremock::MockServer::start().await;
        // The page's space is read before the move; the read after it fails.
        mount_content_space(&server, "12345", "ENG", Some(1)).await;
        mount_move(&server, 1).await;
        mount_ancestor_fetch(&server, "12345", "456").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let moved = ConfluenceApi::new(client)
            .move_page("12345", "456", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        // Where it went was not read, so no change of space is claimed.
        assert_eq!(moved.space_key, None);
        assert_eq!(moved.previous_space_key, None);
        let warning = moved.warning.unwrap();
        assert!(warning.starts_with("Page 12345 was moved"), "{warning}");
        assert!(warning.contains("404"), "{warning}");
    }

    #[tokio::test]
    async fn move_page_before_success() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/before/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_ancestor_fetch(&server, "12345", "789").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let moved = api
            .move_page(
                "12345",
                "456",
                MovePosition::Before,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap();
        assert_eq!(moved.parent_id.as_deref(), Some("789"));
    }

    #[tokio::test]
    async fn move_page_after_success() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/after/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_ancestor_fetch(&server, "12345", "789").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let moved = api
            .move_page(
                "12345",
                "456",
                MovePosition::After,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap();
        assert_eq!(moved.id, "12345");
    }

    #[tokio::test]
    async fn move_page_forbidden_surfaces_reason() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "errors": [{"detail": "User cannot move page"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("insufficient permissions"));
        assert!(msg.contains("User cannot move page"));
    }

    #[tokio::test]
    async fn move_page_not_found() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/99999/move/append/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Page not found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .move_page(
                "99999",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"));
        assert!(msg.contains("Page not found"));
    }

    #[tokio::test]
    async fn move_page_other_error_falls_through_to_generic() {
        let server = wiremock::MockServer::start().await;
        mount_spaces(
            &server,
            &[("12345", "ENG"), ("99999", "ENG"), ("456", "ENG")],
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn a_move_that_cannot_be_read_back_still_reports_the_move() {
        // Only the move succeeds; then the page, the ancestors, or both fail.
        for (page_status, ancestors_status) in [(500, 200), (200, 503), (500, 503)] {
            let server = wiremock::MockServer::start().await;
            mount_spaces(&server, &[("12345", "ENG"), ("456", "ENG")]).await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/content/12345/move/append/456",
                ))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"pageId": "12345"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(wiremock::ResponseTemplate::new(page_status).set_body_json(
                    serde_json::json!({
                        "id": "12345", "title": "Moved Page", "status": "current",
                        "spaceId": "1", "parentId": "456"
                    }),
                ))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(ancestors_status)
                    .set_body_json(serde_json::json!({"results": [{"id": "456"}]})),
            )
            .mount(&server)
            .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let moved = ConfluenceApi::new(client)
                .move_page(
                    "12345",
                    "456",
                    MovePosition::Append,
                    CrossSpaceMove::Refuse(None),
                )
                .await
                .unwrap();

            let warning = moved.warning.unwrap();
            assert!(warning.starts_with("Page 12345 was moved"), "{warning}");
            assert_eq!(moved.id, "12345");
            assert_eq!(moved.title.is_some(), page_status == 200);
            assert_eq!(moved.ancestors.is_some(), ancestors_status == 200);
            for status in [page_status, ancestors_status] {
                assert!(
                    status == 200 || warning.contains(&status.to_string()),
                    "{warning}"
                );
            }
        }
    }

    /// Mounts the read a move makes of content `id`, answered at most `times`
    /// times. Content in the trash is given no `space`.
    async fn mount_move_content(
        server: &wiremock::MockServer,
        id: &str,
        content_type: &str,
        status: &str,
        space: Option<&str>,
        times: Option<u64>,
    ) {
        let mut content = serde_json::json!({"id": id, "type": content_type, "status": status});
        if let Some(key) = space {
            content["space"] = serde_json::json!({"id": 1, "key": key});
        }
        let mock = wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/{id}"
            )))
            .and(wiremock::matchers::query_param("expand", "space"))
            .and(wiremock::matchers::query_param("status", "any"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(content));
        match times {
            Some(times) => mock.up_to_n_times(times).mount(server).await,
            None => mock.mount(server).await,
        }
    }

    /// Mounts the read-back of content 12345 from v2 `collection`: itself, then
    /// its ancestors, each answered with the status and body given. A folder is
    /// asked for in v2 before the move and for its type after it too; these
    /// bodies do not say enough, so v1 answers those two reads.
    async fn mount_container_read_back(
        server: &wiremock::MockServer,
        collection: &str,
        item: (u16, serde_json::Value),
        ancestors: (u16, serde_json::Value),
    ) {
        let item_reads = if collection == "folders" { 3 } else { 1 };
        for (path, (status, body), reads) in [
            (format!("/wiki/api/v2/{collection}/12345"), item, item_reads),
            (
                format!("/wiki/api/v2/{collection}/12345/ancestors"),
                ancestors,
                1,
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
                .expect(reads)
                .mount(server)
                .await;
        }
    }

    /// Mounts the read-back of content 12345, now under folder 456.
    async fn mount_moved_container(server: &wiremock::MockServer, collection: &str) {
        mount_container_read_back(
            server,
            collection,
            (
                200,
                serde_json::json!({"id": "12345", "title": "Plans", "parentId": "456"}),
            ),
            (
                200,
                serde_json::json!({"results": [
                    {"id": "10", "type": "page"}, {"id": "456", "type": "folder"}
                ]}),
            ),
        )
        .await;
    }

    /// The requests a move sent that read ancestors through the v2 page
    /// endpoint, as only a moved page's are.
    async fn page_ancestor_reads(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path())
            .filter(|path| path.starts_with("/wiki/api/v2/pages/") && path.ends_with("/ancestors"))
            .count()
    }

    async fn move_12345(
        server: &wiremock::MockServer,
        position: MovePosition,
        cross_space: CrossSpaceMove,
    ) -> Result<MovedPage> {
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        ConfluenceApi::new(client)
            .move_page("12345", "456", position, cross_space)
            .await
    }

    #[tokio::test]
    async fn what_is_not_a_page_is_read_back_through_its_own_endpoints() {
        for (content_type, collection) in TREE_COLLECTIONS {
            if content_type == PAGE_CONTENT_TYPE {
                continue;
            }
            let server = wiremock::MockServer::start().await;
            mount_move_content(&server, "12345", content_type, "current", Some("ENG"), None).await;
            mount_move_content(&server, "456", "folder", "current", Some("ENG"), None).await;
            mount_move(&server, 1).await;
            mount_moved_container(&server, collection).await;

            let moved = move_12345(&server, MovePosition::Append, CrossSpaceMove::Refuse(None))
                .await
                .unwrap();

            assert_eq!(moved.title.as_deref(), Some("Plans"), "{content_type}");
            assert_eq!(moved.parent_id.as_deref(), Some("456"));
            assert_eq!(
                moved.ancestors,
                Some(vec!["10".to_string(), "456".to_string()])
            );
            assert_eq!(moved.space_key.as_deref(), Some("ENG"));
            assert_eq!(moved.warning, None);
            assert_eq!(page_ancestor_reads(&server).await, 0, "{content_type}");
        }
    }

    #[tokio::test]
    async fn a_folder_moved_to_the_top_of_a_space_has_no_parent() {
        let server = wiremock::MockServer::start().await;
        mount_move_content(&server, "12345", "folder", "current", Some("ENG"), None).await;
        mount_move_content(&server, "456", "page", "current", Some("ENG"), None).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/before/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        mount_container_read_back(
            &server,
            "folders",
            (
                200,
                serde_json::json!({"id": "12345", "title": "Plans", "parentId": null}),
            ),
            (200, serde_json::json!({"results": []})),
        )
        .await;

        let moved = move_12345(&server, MovePosition::Before, CrossSpaceMove::Refuse(None))
            .await
            .unwrap();

        assert_eq!(moved.parent_id, None);
        assert_eq!(moved.ancestors, Some(Vec::new()));
        assert_eq!(moved.warning, None);
    }

    #[tokio::test]
    async fn a_folder_that_cannot_be_read_back_is_named_in_the_warning() {
        for (item_status, ancestors_status) in [(500, 200), (200, 503), (500, 503)] {
            let server = wiremock::MockServer::start().await;
            mount_move_content(&server, "12345", "folder", "current", Some("ENG"), None).await;
            mount_move_content(&server, "456", "folder", "current", Some("ENG"), None).await;
            mount_move(&server, 1).await;
            mount_container_read_back(
                &server,
                "folders",
                (
                    item_status,
                    serde_json::json!({"id": "12345", "title": "Plans", "parentId": "456"}),
                ),
                (
                    ancestors_status,
                    serde_json::json!({"results": [{"id": "456"}]}),
                ),
            )
            .await;

            let moved = move_12345(&server, MovePosition::Append, CrossSpaceMove::Refuse(None))
                .await
                .unwrap();

            let warning = moved.warning.unwrap();
            assert!(
                warning.starts_with(
                    "Folder 12345 was moved, but its new position could not be read back: "
                ),
                "{warning}"
            );
            assert_eq!(moved.title.is_some(), item_status == 200);
            assert_eq!(moved.parent_id.is_some(), item_status == 200);
            assert_eq!(moved.ancestors.is_some(), ancestors_status == 200);
            for status in [item_status, ancestors_status] {
                assert!(
                    status == 200 || warning.contains(&status.to_string()),
                    "{warning}"
                );
            }
        }
    }

    #[tokio::test]
    async fn the_type_read_before_the_move_is_used_when_the_read_after_it_does_not_give_one() {
        // The read after the move fails, or answers without a type.
        for after in [
            wiremock::ResponseTemplate::new(500).set_body_string("boom"),
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"space": {"key": "ENG"}})),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_move_content(&server, "12345", "folder", "current", Some("ENG"), Some(1)).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/rest/api/content/12345"))
                .respond_with(after)
                .mount(&server)
                .await;
            mount_move_content(&server, "456", "folder", "current", Some("ENG"), None).await;
            mount_move(&server, 1).await;
            mount_moved_container(&server, "folders").await;

            let moved = move_12345(&server, MovePosition::Append, CrossSpaceMove::Refuse(None))
                .await
                .unwrap();

            assert_eq!(moved.title.as_deref(), Some("Plans"));
            assert!(
                moved
                    .warning
                    .as_deref()
                    .is_none_or(|warning| warning.starts_with("Folder 12345 was moved")),
                "{:?}",
                moved.warning
            );
            assert_eq!(page_ancestor_reads(&server).await, 0);
        }
    }

    #[tokio::test]
    async fn an_allowed_folder_move_finds_the_type_after_the_move_when_it_could_not_before() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/12345"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_move_content(&server, "12345", "folder", "current", Some("OPS"), None).await;
        mount_move(&server, 1).await;
        mount_moved_container(&server, "folders").await;

        let moved = move_12345(&server, MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        assert_eq!(moved.title.as_deref(), Some("Plans"));
        let warning = moved.warning.unwrap();
        assert!(
            warning.starts_with("Folder 12345 was moved, but the space it was in"),
            "{warning}"
        );
        assert_eq!(page_ancestor_reads(&server).await, 0);
    }

    #[tokio::test]
    async fn a_folder_refused_another_space_is_named_with_what_is_under_it() {
        let server = wiremock::MockServer::start().await;
        mount_move_content(&server, "12345", "folder", "current", Some("ENG"), None).await;
        mount_move_content(&server, "456", "page", "current", Some("OPS"), None).await;
        mount_move(&server, 0).await;

        let err = move_12345(&server, MovePosition::Append, CrossSpaceMove::Refuse(None))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to move folder 12345 from space ENG to space OPS, the space of target \
             456: that changes the permissions, URL and search scope of the folder and of \
             everything under it. Nothing was moved."
        );
    }

    #[tokio::test]
    async fn trashed_content_and_blog_posts_are_refused_before_the_move_is_sent() {
        // What moves, then the target: (type, status), and the refusal.
        let cases = [
            (
                ("folder", "trashed"),
                ("page", "current"),
                "Move failed: folder 12345 is in the trash. Restore it first. Nothing was moved.",
            ),
            (
                ("page", "trashed"),
                ("page", "current"),
                "Move failed: page 12345 is in the trash. Restore it first. Nothing was moved.",
            ),
            (
                ("folder", "current"),
                ("folder", "trashed"),
                "Move failed: target folder 456 is in the trash. Name a target that is not. \
                 Nothing was moved.",
            ),
            (
                ("blogpost", "current"),
                ("folder", "current"),
                "Move failed: 12345 is a blog post, which Confluence cannot move. Nothing was \
                 moved.",
            ),
            (
                ("folder", "current"),
                ("blogpost", "current"),
                "Move failed: target 456 is a blog post, and Confluence moves nothing under, \
                 before or after one. Name a page or folder. Nothing was moved.",
            ),
        ];
        for (source, target, refusal) in cases {
            for cross_space in [CrossSpaceMove::Refuse(None), CrossSpaceMove::Allow] {
                let server = wiremock::MockServer::start().await;
                for (id, (content_type, status)) in [("12345", source), ("456", target)] {
                    // Confluence gives content in the trash no space.
                    let space = (status != "trashed").then_some("ENG");
                    mount_move_content(&server, id, content_type, status, space, None).await;
                }
                mount_move(&server, 0).await;

                let err = move_12345(&server, MovePosition::Append, cross_space)
                    .await
                    .unwrap_err();

                assert_eq!(format!("{err:#}"), refusal, "{cross_space:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_move_is_not_sent_when_confluence_gives_no_space_to_compare() {
        for (without, named) in [("12345", "page or folder 12345"), ("456", "target 456")] {
            let server = wiremock::MockServer::start().await;
            for id in ["12345", "456"] {
                let space = (id != without).then_some("ENG");
                mount_move_content(&server, id, "folder", "current", space, None).await;
            }
            mount_move(&server, 0).await;

            let err = move_12345(&server, MovePosition::Append, CrossSpaceMove::Refuse(None))
                .await
                .unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "Failed to read the space of {named}; nothing was moved: Confluence did \
                     not say which space it is in"
                )
            );
        }
    }

    /// Mounts a move of folder 12345 that Confluence answers with `status` and
    /// `body`, and returns the error of the move.
    async fn failed_folder_move(position: MovePosition, status: u16, body: &str) -> String {
        let server = wiremock::MockServer::start().await;
        mount_move_content(&server, "12345", "folder", "current", Some("ENG"), None).await;
        mount_move_content(&server, "456", "folder", "current", Some("ENG"), None).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/12345/move/{}/456",
                position.as_str()
            )))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;

        let err = move_12345(&server, position, CrossSpaceMove::Refuse(None))
            .await
            .unwrap_err();
        format!("{err:#}")
    }

    #[tokio::test]
    async fn a_move_confluence_refuses_says_why() {
        let body = serde_json::json!({
            "statusCode": 400,
            "message": "com.atlassian.confluence.api.service.exceptions.api.BadRequestException: \
                        Cannot move the content here as it creates a parent-child loop."
        })
        .to_string();
        for (position, relation) in [
            (MovePosition::Append, "under"),
            (MovePosition::Before, "before"),
            (MovePosition::After, "after"),
        ] {
            assert_eq!(
                failed_folder_move(position, 400, &body).await,
                format!(
                    "Move failed: Confluence refused to move folder 12345 {relation} target \
                     456: Cannot move the content here as it creates a parent-child loop. \
                     Nothing was moved."
                )
            );
        }
    }

    #[tokio::test]
    async fn a_failed_move_names_what_did_not_move() {
        for status in [403, 404] {
            let message = failed_folder_move(MovePosition::Append, status, "no").await;
            assert!(message.contains("folder 12345"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_refusal_with_no_reason_is_reported_as_the_api_answered() {
        let message = failed_folder_move(MovePosition::Append, 400, "Bad request").await;
        assert!(
            message.contains("HTTP 400") && message.contains("Bad request"),
            "{message}"
        );
        assert!(!message.contains("Nothing was moved"), "{message}");
    }

    #[test]
    fn move_refusal_reasons_are_read_from_the_error_message() {
        let reason = |message: &str| {
            move_refusal_reason(&serde_json::json!({ "message": message }).to_string())
        };
        // A reason with no full stop gets one.
        assert_eq!(
            reason("com.atlassian.confluence.BadRequestException: Same content").as_deref(),
            Some("Same content.")
        );
        // Only an Atlassian class name is taken off the front.
        assert_eq!(
            reason("A title with Exception: in it!").as_deref(),
            Some("A title with Exception: in it!")
        );
        assert_eq!(
            reason("com.atlassian.confluence.BadRequestException: "),
            None
        );
        assert_eq!(reason("  "), None);
        assert_eq!(move_refusal_reason("<html></html>"), None);
        assert_eq!(move_refusal_reason(r#"{"errors": []}"#), None);
        assert_eq!(move_refusal_reason(r#"{"message": 1}"#), None);
    }

    #[test]
    fn move_messages_name_each_kind_of_content() {
        assert_eq!(move_noun(Some("folder")), "folder");
        assert_eq!(move_noun(Some("blogpost")), "blog post");
        assert_eq!(move_noun(None), "content");
        assert_eq!(container_collection(Some("folder")), Some("folders"));
        for other in [Some("page"), Some("comment"), None] {
            assert_eq!(container_collection(other), None, "{other:?}");
        }
    }

    #[tokio::test]
    async fn copy_page_reports_the_title_confluence_stored() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99999", "title": "Report (2)"})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let copy = ConfluenceApi::new(client)
            .copy_page("12345", &parent("456"), "Report", CopyOptions::default())
            .await
            .unwrap();

        assert_eq!(copy.title.as_deref(), Some("Report (2)"));
    }

    #[tokio::test]
    async fn copy_page_refuses_a_blank_title_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        for title in ["", "   ", "\t"] {
            let error = api
                .copy_page("12345", &parent("456"), title, CopyOptions::default())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("Nothing was copied"), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── check_new_content / check_title_change ──────────────────────

    /// A Confluence API backed by a fresh mock server.
    async fn mock_api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// The paths and queries of the requests `server` received.
    async fn requested(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}"));
                format!("{} {}{}", r.method, r.url.path(), query.unwrap_or_default())
            })
            .collect()
    }

    #[tokio::test]
    async fn check_new_content_looks_up_the_trimmed_title_among_current_and_archived_pages() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;

        let space_id = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "New Page ",
                None,
                PageStatus::Current,
            )
            .await
            .unwrap();
        assert_eq!(space_id.space_id, "98765");
        assert_eq!(space_id.unchecked, None);
        assert_eq!(
            requested(&server).await,
            [
                "GET /wiki/api/v2/spaces?limit=1&keys=ENG",
                "GET /wiki/api/v2/spaces/98765/pages?title=New%20Page&status=current,archived",
            ]
        );
    }

    #[tokio::test]
    async fn check_new_content_names_the_page_that_holds_the_title() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "555", "title": "new page", "status": "current"}]),
        )
        .await;

        let error = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "New Page",
                None,
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The title \"New Page\" is taken in space ENG: page 555 is titled \"new page\", and \
             Confluence allows one page per title in a space, ignoring case. Choose another title"
        );
    }

    #[tokio::test]
    async fn check_new_content_names_an_archived_holder() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "555", "title": "Old", "status": "archived"}]),
        )
        .await;

        let error = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Old",
                None,
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("archived page 555"), "{error}");
    }

    #[tokio::test]
    async fn check_new_content_of_a_draft_does_not_look_up_the_title() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "555", "title": "Taken", "status": "current"}]),
        )
        .await;

        api.check_new_content(
            ConfluenceContentType::Page,
            "ENG",
            "Taken",
            None,
            PageStatus::Draft,
        )
        .await
        .unwrap();
        assert_eq!(
            requested(&server).await,
            ["GET /wiki/api/v2/spaces?limit=1&keys=ENG"]
        );
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_title_too_long_without_a_request() {
        let (server, api) = mock_api().await;
        // 128 emoji are 256 UTF-16 code units.
        let error = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                &"😀".repeat(128),
                None,
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("this one has 256"), "{error}");
        assert!(requested(&server).await.is_empty());
    }

    #[tokio::test]
    async fn check_new_content_ignores_a_blank_title_in_the_lookup() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        api.check_new_content(
            ConfluenceContentType::Page,
            "ENG",
            "  ",
            None,
            PageStatus::Current,
        )
        .await
        .unwrap();
        assert_eq!(requested(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_parent_in_another_space() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_parent(&server, "11111", "current", 4242, "OPS").await;

        let error = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Child",
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Parent 11111 is in space OPS, not ENG: a page is created in its parent's space. \
             Name a parent in ENG, or create the page in OPS"
        );
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_trashed_or_archived_parent() {
        for status in ["trashed", "archived", "deleted"] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent(&server, "11111", status, 98765, "ENG").await;

            let error = api
                .check_new_content(
                    ConfluenceContentType::Page,
                    "ENG",
                    "Child",
                    Some("11111"),
                    PageStatus::Current,
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Parent 11111 is {status}: a page can be created only under a current or \
                     draft page or folder"
                )
            );
        }
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_parent_that_cannot_have_children() {
        for (kind, noun) in [
            ("blogpost", "a blog post"),
            ("comment", "a comment"),
            ("attachment", "an attachment"),
        ] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent_of_type(
                &server, "11111", kind, "current", 98765, "ENG",
            )
            .await;

            let error = api
                .check_new_content(
                    ConfluenceContentType::Page,
                    "ENG",
                    "Child",
                    Some("11111"),
                    PageStatus::Current,
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Parent 11111 is {noun}, which cannot have a page under it. Name another \
                     parent, or create the page without one"
                )
            );
        }
    }

    #[tokio::test]
    async fn check_new_content_leaves_a_parent_of_another_type_to_the_create() {
        for kind in ["page", "folder", "whiteboard", "database", ""] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent_of_type(
                &server, "11111", kind, "current", 98765, "ENG",
            )
            .await;
            api.check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Child",
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_missing_parent() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/11111"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No content"))
            .mount(&server)
            .await;

        let error = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Child",
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Parent 11111 not found, or you may not view it (HTTP 404)"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn check_new_content_compares_the_space_key_when_the_parent_gives_no_space_id() {
        for (key, accepted) in [("eng", true), ("OPS", false)] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/rest/api/content/11111"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"type": "folder", "space": {"key": key}}),
                    ),
                )
                .mount(&server)
                .await;
            let result = api
                .check_new_content(
                    ConfluenceContentType::Page,
                    "ENG",
                    "Child",
                    Some("11111"),
                    PageStatus::Current,
                )
                .await;
            assert_eq!(result.is_ok(), accepted, "{key}: {result:?}");
        }
    }

    #[tokio::test]
    async fn check_new_content_leaves_a_parent_of_another_status_to_the_create() {
        for status in ["current", "draft", "historical", ""] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent(&server, "11111", status, 98765, "ENG").await;
            api.check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Child",
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn check_new_content_leaves_a_parent_without_a_space_to_the_create() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/11111"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"status": "current"})),
            )
            .mount(&server)
            .await;
        api.check_new_content(
            ConfluenceContentType::Page,
            "ENG",
            "Child",
            Some("11111"),
            PageStatus::Current,
        )
        .await
        .unwrap();
    }

    /// 2026-11-30 at noon UTC: the publication date of a blog post created
    /// now on a site whose time zone is UTC.
    fn noon() -> blog_date::FixedNow {
        blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap())
    }

    /// Creates a published blog post titled `title` in space ENG (ID 98765)
    /// as far as [`ConfluenceApi::check_new_content`] goes.
    async fn check_new_blog_post(api: &ConfluenceApi, title: &str) -> Result<NewContentCheck> {
        api.check_new_content(
            ConfluenceContentType::BlogPost,
            "ENG",
            title,
            None,
            PageStatus::Current,
        )
        .await
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_title_a_blog_post_of_the_same_date_holds() {
        let _now = noon();
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_blog_title_lookup(
            &server,
            "98765",
            serde_json::json!([
                crate::test_support::dated_blog_post("554", "taken", "2026/11/29"),
                crate::test_support::dated_blog_post("555", "taken", "2026/11/30"),
            ]),
        )
        .await;

        let error = check_new_blog_post(&api, " Taken ").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "The title \" Taken \" is taken in space ENG on 2026-11-30: blog post 555 of that \
             date is titled \"taken\", and Confluence allows one blog post per title a day in a \
             space, ignoring case. Choose another title"
        );
        assert_eq!(
            requested(&server).await,
            [
                "GET /wiki/api/v2/spaces?limit=1&keys=ENG",
                "GET /wiki/rest/api/settings/systemInfo",
                "GET /wiki/api/v2/spaces/98765/blogposts?title=Taken&status=current&limit=250",
            ]
        );
    }

    #[tokio::test]
    async fn check_new_content_lets_a_blog_post_take_a_title_held_on_another_date() {
        let _now = noon();
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_blog_title_lookup(
            &server,
            "98765",
            serde_json::json!([
                crate::test_support::dated_blog_post("554", "Taken", "2026/11/29"),
                {"id": "556", "title": "Taken", "status": "current"},
            ]),
        )
        .await;
        let check = check_new_blog_post(&api, "Taken").await.unwrap();
        assert_eq!(
            check,
            NewContentCheck {
                space_id: "98765".to_string(),
                unchecked: None
            }
        );
        // A blank title is not looked up.
        check_new_blog_post(&api, "  ").await.unwrap();
        assert_eq!(
            requested(&server)
                .await
                .iter()
                .filter(|r| r.contains("blogposts"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn check_new_content_dates_a_blog_post_in_the_sites_zone() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/settings/systemInfo",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"defaultTimeZone": "Australia/Sydney"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/98765/blogposts",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        crate::test_support::dated_blog_post("555", "T", "2026/11/25"),
                        crate::test_support::dated_blog_post("556", "T", "2026/11/26"),
                    ]
                })),
            )
            .mount(&server)
            .await;

        // 03:00 UTC is 14:00 on 2026-11-25 in Sydney, the site's zone.
        {
            let _now = blog_date::fix_now("2026-11-25T03:00:00Z".parse().unwrap());
            let error = check_new_blog_post(&api, "T").await.unwrap_err();
            assert!(error.to_string().contains("blog post 555"), "{error}");
        }
        // 20:00 UTC is the next morning in Sydney: the site's date, not UTC's.
        {
            let _now = blog_date::fix_now("2026-11-25T20:00:00Z".parse().unwrap());
            let error = check_new_blog_post(&api, "T").await.unwrap_err();
            assert!(error.to_string().contains("blog post 556"), "{error}");
        }
        // 13:02 UTC is just after midnight in Sydney: the date is not known.
        let _now = blog_date::fix_now("2026-11-25T13:02:00Z".parse().unwrap());
        let unchecked = check_new_blog_post(&api, "T")
            .await
            .unwrap()
            .unchecked
            .unwrap();
        assert_eq!(
            unchecked,
            "the title was not checked against the blog posts of space ENG: it is within 5 \
             minutes of midnight in Australia/Sydney, so the date Confluence gives the post is \
             not known. Confluence refuses a title another blog post of the same date holds"
        );
        assert!(
            !requested(&server)
                .await
                .iter()
                .any(|r| r.contains("/rest/api/3/myself")),
            "the user's profile was read"
        );
    }

    #[tokio::test]
    async fn check_new_content_reports_a_blog_post_title_it_could_not_check() {
        let _now = noon();
        for (status, info, reason) in [
            (404, serde_json::json!({}), "could not be read"),
            (200, serde_json::json!({}), "named no default time zone"),
            (
                200,
                serde_json::json!({"defaultTimeZone": " "}),
                "named no default time zone",
            ),
            (
                200,
                serde_json::json!({"defaultTimeZone": "Mars/Olympus"}),
                "\"Mars/Olympus\" is not known here",
            ),
        ] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/settings/systemInfo",
                ))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(info))
                .mount(&server)
                .await;

            let check = check_new_blog_post(&api, "Taken").await.unwrap();
            let unchecked = check.unchecked.unwrap();
            assert!(
                unchecked.contains("the site's time zone could not be read"),
                "{unchecked}"
            );
            assert!(unchecked.contains(reason), "{unchecked}");
            assert!(
                !requested(&server)
                    .await
                    .iter()
                    .any(|r| r.contains("blogposts")),
                "the blog posts were looked up"
            );
        }
    }

    /// A real create says that the title was not checked, before it is sent,
    /// so it is known when Confluence refuses the create too (issue
    /// rust-works/jiraiya#612).
    #[tokio::test]
    async fn create_content_reports_a_blog_post_title_it_could_not_check() {
        let _now = noon();
        for status in [200, 400] {
            let (server, api) = mock_api().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/settings/systemInfo",
                ))
                .respond_with(wiremock::ResponseTemplate::new(404))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
                .respond_with(
                    wiremock::ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({"id": "888"})),
                )
                .expect(1)
                .mount(&server)
                .await;

            let body = ValidatedAdfDocument::empty();
            let (result, warned) =
                warnings::collect(api.create_blog_post("ENG", "T", &body, PageStatus::Current))
                    .await;

            assert_eq!(result.ok().as_deref(), (status == 200).then_some("888"));
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with(
                    "the title was not checked against the blog posts of space ENG: the site's \
                     time zone could not be read"
                ),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_content_warns_of_nothing_when_the_title_was_checked_or_not_held() {
        let _now = noon();
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_blog_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "888"})),
            )
            .expect(2)
            .mount(&server)
            .await;

        let body = ValidatedAdfDocument::empty();
        // A draft holds no title, so it has nothing left unchecked.
        for status in [PageStatus::Current, PageStatus::Draft] {
            let (result, warned) =
                warnings::collect(api.create_blog_post("ENG", "T", &body, status)).await;
            assert_eq!(result.unwrap(), "888");
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn check_new_content_of_a_draft_blog_post_checks_only_the_length() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        api.check_new_content(
            ConfluenceContentType::BlogPost,
            "ENG",
            "Taken",
            None,
            PageStatus::Draft,
        )
        .await
        .unwrap();
        assert_eq!(
            requested(&server).await,
            ["GET /wiki/api/v2/spaces?limit=1&keys=ENG"]
        );

        let error = api
            .check_new_content(
                ConfluenceContentType::BlogPost,
                "ENG",
                &"x".repeat(256),
                None,
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("at most 255"), "{error}");
    }

    #[tokio::test]
    async fn check_new_content_refuses_a_blog_post_parent_without_a_request() {
        let (server, api) = mock_api().await;
        let error = api
            .check_new_content(
                ConfluenceContentType::BlogPost,
                "ENG",
                "Post",
                Some("11111"),
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no parent page"), "{error}");
        assert!(requested(&server).await.is_empty());
    }

    /// Blog post 777 titled "Release notes" in space ENG, with `status`.
    fn blog_post_item(status: &str) -> ContentItem {
        ContentItem {
            id: "777".to_string(),
            title: "Release notes".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::BlogPost,
                space_key: "ENG".to_string(),
                status: Some(status.to_string()),
                version: Some(2),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    /// Mocks the read of blog post 777, published on 2026-11-30 (or with no
    /// date in its link when `webui` is `None`), and the space lookup.
    async fn mount_blog_post_777(server: &wiremock::MockServer, webui: Option<&str>) {
        crate::test_support::mount_title_lookup(server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "title": "Release notes", "_links": {"webui": webui}}),
            ))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn check_title_change_of_a_blog_post_compares_the_posts_of_its_date() {
        let (server, api) = mock_api().await;
        mount_blog_post_777(
            &server,
            Some("/spaces/ENG/blog/2026/11/25/777/Release+notes"),
        )
        .await;
        crate::test_support::mount_blog_title_lookup(
            &server,
            "98765",
            serde_json::json!([
                crate::test_support::dated_blog_post("777", "other", "2026/11/25"),
                crate::test_support::dated_blog_post("554", "other", "2026/11/30"),
                crate::test_support::dated_blog_post("555", "other", "2026/11/25"),
            ]),
        )
        .await;

        let error = api
            .check_title_change(
                ConfluenceContentType::BlogPost,
                "777",
                &blog_post_item("current"),
                Some("Other"),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().starts_with(
                "The title \"Other\" is taken in space ENG on 2026-11-25: blog post 555"
            ),
            "{error}"
        );
        // The post's own date needs no time zone.
        assert_eq!(
            requested(&server).await,
            [
                "GET /wiki/api/v2/spaces?limit=1&keys=ENG",
                "GET /wiki/api/v2/blogposts/777",
                "GET /wiki/api/v2/spaces/98765/blogposts?title=Other&status=current&limit=250",
            ]
        );
    }

    #[tokio::test]
    async fn check_title_change_of_a_blog_post_allows_a_title_held_on_another_date() {
        let (server, api) = mock_api().await;
        mount_blog_post_777(
            &server,
            Some("/spaces/ENG/blog/2026/11/25/777/Release+notes"),
        )
        .await;
        crate::test_support::mount_blog_title_lookup(
            &server,
            "98765",
            serde_json::json!([crate::test_support::dated_blog_post(
                "554",
                "Other",
                "2026/11/30"
            )]),
        )
        .await;
        api.check_title_change(
            ConfluenceContentType::BlogPost,
            "777",
            &blog_post_item("current"),
            Some("Other"),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn check_title_change_of_a_blog_post_without_a_dated_link_is_not_looked_up() {
        let (server, api) = mock_api().await;
        mount_blog_post_777(&server, None).await;
        api.check_title_change(
            ConfluenceContentType::BlogPost,
            "777",
            &blog_post_item("current"),
            Some("Other"),
        )
        .await
        .unwrap();
        assert!(!requested(&server)
            .await
            .iter()
            .any(|r| r.contains("title=")));
    }

    #[tokio::test]
    async fn check_title_change_of_a_draft_blog_post_checks_only_the_length() {
        let (server, api) = mock_api().await;
        let post = blog_post_item("draft");
        api.check_title_change(ConfluenceContentType::BlogPost, "777", &post, Some("Other"))
            .await
            .unwrap();
        assert!(requested(&server).await.is_empty());
        let error = api
            .check_title_change(
                ConfluenceContentType::BlogPost,
                "777",
                &post,
                Some(&"x".repeat(256)),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("at most 255"), "{error}");
    }

    /// Page 12345 titled "Test Page" in space ENG, with `status`.
    fn page_item(status: &str) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Test Page".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some(status.to_string()),
                version: Some(3),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    #[tokio::test]
    async fn check_title_change_reads_nothing_when_the_title_stays() {
        let (server, api) = mock_api().await;
        let page = page_item("current");
        api.check_title_change(ConfluenceContentType::Page, "12345", &page, None)
            .await
            .unwrap();
        api.check_title_change(
            ConfluenceContentType::Page,
            "12345",
            &page,
            Some("Test Page"),
        )
        .await
        .unwrap();
        assert!(requested(&server).await.is_empty());
    }

    #[tokio::test]
    async fn check_title_change_of_a_draft_reads_nothing() {
        let (server, api) = mock_api().await;
        api.check_title_change(
            ConfluenceContentType::Page,
            "12345",
            &page_item("draft"),
            Some("Taken"),
        )
        .await
        .unwrap();
        assert!(requested(&server).await.is_empty());
    }

    #[tokio::test]
    async fn check_title_change_refuses_a_title_too_long_without_a_request() {
        let (server, api) = mock_api().await;
        let error = api
            .check_title_change(
                ConfluenceContentType::Page,
                "12345",
                &page_item("draft"),
                Some(&"x".repeat(256)),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("at most 255"), "{error}");
        assert!(requested(&server).await.is_empty());
    }

    #[tokio::test]
    async fn check_title_change_ignores_the_page_itself() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "12345", "title": "Test Page", "status": "current"}]),
        )
        .await;
        // Only the case changes, and the only holder is the page.
        api.check_title_change(
            ConfluenceContentType::Page,
            "12345",
            &page_item("current"),
            Some("TEST PAGE"),
        )
        .await
        .unwrap();
        assert_eq!(requested(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn check_title_change_refuses_a_title_another_page_holds() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([
                {"id": "12345", "title": "Test Page", "status": "current"},
                {"id": "555", "title": "Other", "status": "current"}
            ]),
        )
        .await;
        let error = api
            .check_title_change(
                ConfluenceContentType::Page,
                "12345",
                &page_item("current"),
                Some("Other"),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("page 555"), "{error}");
    }

    #[tokio::test]
    async fn check_title_change_of_a_jira_item_reads_nothing() {
        let (server, api) = mock_api().await;
        let mut item = page_item("current");
        item.metadata = ContentMetadata::Jira {
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            parent: None,
        };
        api.check_title_change(ConfluenceContentType::Page, "12345", &item, Some("Other"))
            .await
            .unwrap();
        assert!(requested(&server).await.is_empty());
    }

    #[tokio::test]
    async fn update_content_refuses_a_title_another_page_holds_and_sends_nothing() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_confluence_mock().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "555", "title": "Other", "status": "current"}]),
        )
        .await;

        let error = api
            .update_content("12345", &ValidatedAdfDocument::empty(), Some("Other"), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("page 555"), "{error}");
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET));
    }

    #[tokio::test]
    async fn copy_page_refuses_a_title_too_long_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        let error = api
            .copy_page(
                "12345",
                &parent("456"),
                &"x".repeat(256),
                CopyOptions::default(),
            )
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.starts_with("Nothing was copied"), "{message}");
        assert!(message.contains("at most 255"), "{message}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn copy_page_returns_new_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "destination": {"type": "parent_page", "value": "456"},
                "pageTitle": "Copy of Page",
                "copyAttachments": true,
                "copyPermissions": false,
                "copyProperties": true,
                "copyLabels": true,
                "copyCustomContents": false
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99999"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let new_id = api
            .copy_page(
                "12345",
                &parent("456"),
                "Copy of Page",
                CopyOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(new_id.id, "99999");
    }

    #[tokio::test]
    async fn copy_page_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .copy_page("12345", &parent("456"), "Copy", CopyOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── get_space ───────────────────────────────────────────────────

    /// A single-space response with its labels and operations embedded;
    /// `has_more` marks both lists as cut short.
    fn space_details_json(has_more: bool) -> serde_json::Value {
        serde_json::json!({
            "id": "123456", "key": "ENG", "name": "Engineering", "type": "global",
            "status": "current", "homepageId": "654321",
            "createdAt": "2026-01-02T03:04:05.000Z", "authorId": "acc-author-1",
            "description": {"plain": {"representation": "plain", "value": "Team space"}},
            "labels": {
                "results": [{"id": "9", "name": "team", "prefix": "global"}],
                "meta": {"hasMore": has_more}
            },
            "operations": {
                "results": [
                    {"operation": "read", "targetType": "space"},
                    {"operation": "create", "targetType": "page"}
                ],
                "meta": {"hasMore": has_more}
            }
        })
    }

    fn space_details_mock(body: serde_json::Value) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .and(wiremock::matchers::query_param(
                "description-format",
                "plain",
            ))
            .and(wiremock::matchers::query_param("include-labels", "true"))
            .and(wiremock::matchers::query_param(
                "include-operations",
                "true",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
    }

    #[tokio::test]
    async fn get_space_by_id_reads_everything_in_one_request() {
        let server = wiremock::MockServer::start().await;
        space_details_mock(space_details_json(false))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = api.get_space(" 123456 ").await.unwrap();
        assert_eq!(space.space.id, "123456");
        assert_eq!(space.space.key, "ENG");
        assert_eq!(space.space.homepage_id.as_deref(), Some("654321"));
        assert_eq!(space.description.as_deref(), Some("Team space"));
        assert_eq!(
            space.created_at.as_deref(),
            Some("2026-01-02T03:04:05.000Z")
        );
        assert_eq!(space.author_id.as_deref(), Some("acc-author-1"));
        assert_eq!(space.labels.len(), 1);
        assert_eq!(space.labels[0].name, "team");
        assert_eq!(space.labels[0].prefix, "global");
        assert_eq!(
            space.operations,
            Some(vec![
                ConfluenceSpaceOperation {
                    operation: "read".to_string(),
                    target_type: "space".to_string()
                },
                ConfluenceSpaceOperation {
                    operation: "create".to_string(),
                    target_type: "page".to_string()
                },
            ])
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_space_by_key_looks_the_id_up_and_completes_cut_short_lists() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "123456"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        space_details_mock(space_details_json(true))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/labels",
            ))
            .and(wiremock::matchers::query_param("limit", "250"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "9", "name": "team", "prefix": "global"},
                        {"id": "10", "name": "docs", "prefix": "global"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/operations",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "operations": [
                        {"operation": "read", "targetType": "space"},
                        {"operation": "create", "targetType": "page"},
                        {"operation": "create", "targetType": "attachment"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = api.get_space("ENG").await.unwrap();
        let labels: Vec<&str> = space.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(labels, ["team", "docs"]);
        let operations = space.operations.unwrap();
        assert_eq!(operations.len(), 3);
        assert_eq!(operations[2].target_type, "attachment");
    }

    #[test]
    fn long_task_failure_gives_the_errors_or_else_the_messages() {
        let mut task = ConfluenceLongTask {
            id: "7".to_string(),
            name: None,
            status: None,
            finished: false,
            successful: false,
            percentage_complete: 50,
            elapsed_ms: None,
            destination_id: None,
            pages_to_copy: None,
            messages: vec!["copy stopped".to_string()],
            errors: vec![],
        };
        assert_eq!(task.failure(), None, "a running task has not failed");
        task.finished = true;
        assert_eq!(
            task.failure().as_deref(),
            Some("Confluence task 7 failed: copy stopped")
        );
        task.messages.clear();
        assert_eq!(task.failure().as_deref(), Some("Confluence task 7 failed"));
        task.status = Some("STATUS_FAILED".to_string());
        task.errors = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            task.failure().as_deref(),
            Some("Confluence task 7 failed (status STATUS_FAILED): a; b")
        );
    }

    #[tokio::test]
    async fn get_space_without_embedded_lists_reads_them_separately() {
        let server = wiremock::MockServer::start().await;
        space_details_mock(serde_json::json!({
            "id": "123456", "key": "ENG",
            "description": {"plain": {"value": ""}}
        }))
        .mount(&server)
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/labels",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/operations",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = api.get_space("123456").await.unwrap();
        // An empty description is no description.
        assert_eq!(space.description, None);
        assert_eq!(space.created_at, None);
        assert_eq!(space.author_id, None);
        assert!(space.labels.is_empty());
        assert_eq!(space.operations.map(|o| o.len()), Some(0));
    }

    #[tokio::test]
    async fn get_space_reads_an_all_digit_value_no_space_has_as_its_id_as_a_key() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/2024"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "2024"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "123456"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        space_details_mock(space_details_json(false))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = api.get_space("2024").await.unwrap();
        assert_eq!(space.space.id, "123456");
    }

    #[tokio::test]
    async fn get_space_reports_a_missing_space() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "123456"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_space("123456").await.unwrap_err().to_string();
        assert!(err.contains("\"123456\" not found"), "{err}");
    }

    #[tokio::test]
    async fn get_space_reports_a_space_gone_between_lookup_and_read() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "123456"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_space("ENG").await.unwrap_err().to_string();
        assert!(err.contains("\"ENG\" not found"), "{err}");
    }

    #[tokio::test]
    async fn get_space_reports_a_failed_read() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = format!("{:#}", api.get_space("123456").await.unwrap_err());
        assert!(
            err.contains("Failed to read Confluence space 123456"),
            "{err}"
        );
        assert!(err.contains("403"), "{err}");
    }

    #[tokio::test]
    async fn get_space_refuses_an_id_unsafe_in_a_path() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "1/2"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_space("ENG").await.unwrap_err().to_string();
        assert!(err.contains("Invalid space ID"), "{err}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_space_refuses_a_blank_value_and_reports_an_unknown_key() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_space("  ").await.unwrap_err().to_string();
        assert!(err.contains("must not be empty"), "{err}");
        let err = api.get_space("NOPE").await.unwrap_err().to_string();
        assert!(err.contains("\"NOPE\" not found"), "{err}");
    }

    #[tokio::test]
    async fn get_space_propagates_an_operations_error() {
        let server = wiremock::MockServer::start().await;
        space_details_mock(serde_json::json!({"id": "123456", "key": "ENG"}))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/labels",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/123456/operations",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = format!("{:#}", api.get_space("123456").await.unwrap_err());
        assert!(
            err.contains("Failed to read Confluence space operations"),
            "{err}"
        );
        assert!(err.contains("500"), "{err}");
    }

    #[tokio::test]
    async fn watch_status_reports_status_of_content() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let status = api
            .watch_status(WatchTarget::Content("12345"), None)
            .await
            .unwrap();
        assert!(status.watching);
    }

    #[tokio::test]
    async fn watch_status_of_a_space_and_a_label() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/space/ENG",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "0000000000000000000acc01",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/label/release-notes",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": false})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = api
            .watch_status(WatchTarget::Space("ENG"), Some("0000000000000000000acc01"))
            .await
            .unwrap();
        assert!(space.watching);
        let label = api
            .watch_status(WatchTarget::Label("release-notes"), None)
            .await
            .unwrap();
        assert!(!label.watching);
    }

    #[tokio::test]
    async fn add_and_remove_a_space_and_a_label_watch() {
        let server = wiremock::MockServer::start().await;
        for method in ["POST", "DELETE"] {
            wiremock::Mock::given(wiremock::matchers::method(method))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/user/watch/space/ENG",
                ))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method(method))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/user/watch/label/release-notes",
                ))
                .and(wiremock::matchers::query_param(
                    "accountId",
                    "0000000000000000000acc01",
                ))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let space = WatchTarget::Space("ENG");
        let label = WatchTarget::Label("release-notes");
        api.add_watcher(space, None).await.unwrap();
        api.add_watcher(label, Some("0000000000000000000acc01"))
            .await
            .unwrap();
        api.remove_watcher(space, None).await.unwrap();
        api.remove_watcher(label, Some("0000000000000000000acc01"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_content_watcher_scopes_account_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "0000000000000000000acc01",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api
            .add_watcher(
                WatchTarget::Content("12345"),
                Some("0000000000000000000acc01")
            )
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn remove_content_watcher_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api
            .remove_watcher(WatchTarget::Content("12345"), None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn content_watcher_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .add_watcher(WatchTarget::Content("12345"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn grant_content_restriction_user_puts_by_operation() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction/byOperation/update/user",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "0000000000000000000acc01",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api
            .grant_content_restriction("12345", "update", Some("0000000000000000000acc01"), None)
            .await
            .is_ok());
    }

    /// Each request `server` received, as `METHOD path?query`.
    async fn sent(server: &wiremock::MockServer) -> Vec<String> {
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

    const GROUP_ID: &str = "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a";

    /// Answers every group search with `groups` (as `[id, name]` pairs).
    async fn mount_group_picker(server: &wiremock::MockServer, groups: &[[&str; 2]]) {
        let results: Vec<_> = groups
            .iter()
            .map(|[id, name]| serde_json::json!({"id": id, "name": name, "type": "group"}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": results })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn revoke_content_restriction_group_name_deletes_by_group_id() {
        let server = wiremock::MockServer::start().await;
        mount_group_picker(&server, &[[GROUP_ID, "devs"], ["other-id", "devs-old"]]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let subject = api_for(&server)
            .revoke_content_restriction("12345", "read", None, Some("devs"))
            .await
            .unwrap();
        assert_eq!(
            subject,
            RestrictionSubject::Group(ConfluenceGroup {
                id: GROUP_ID.to_string(),
                name: "devs".to_string(),
            })
        );
        assert_eq!(
            sent(&server).await,
            [
                "GET /wiki/rest/api/group/picker?query=devs&limit=200".to_string(),
                format!(
                    "DELETE /wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{GROUP_ID}"
                ),
            ]
        );
    }

    #[tokio::test]
    async fn grant_content_restriction_group_id_is_checked_then_put_by_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/by-id"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": GROUP_ID, "name": "devs", "type": "group"}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let subject = api_for(&server)
            .grant_content_restriction("12345", "update", None, Some(GROUP_ID))
            .await
            .unwrap();
        assert_eq!(subject.label(), format!("group devs ({GROUP_ID})"));
        assert_eq!(
            sent(&server).await,
            [
                format!("GET /wiki/rest/api/group/by-id?id={GROUP_ID}"),
                format!(
                    "PUT /wiki/rest/api/content/12345/restriction/byOperation/update/byGroupId/{GROUP_ID}"
                ),
            ]
        );
    }

    /// An ID-shaped value no group has is tried as a name.
    #[tokio::test]
    async fn resolve_group_falls_back_from_an_unknown_id_to_a_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/by-id"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        mount_group_picker(&server, &[["real-id", GROUP_ID]]).await;

        let group = api_for(&server).resolve_group(GROUP_ID).await.unwrap();
        assert_eq!(group.id, "real-id");
        assert_eq!(
            sent(&server).await,
            [
                format!("GET /wiki/rest/api/group/by-id?id={GROUP_ID}"),
                format!("GET /wiki/rest/api/group/picker?query={GROUP_ID}&limit=200"),
            ]
        );

        server.reset().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/by-id"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        mount_group_picker(&server, &[]).await;
        let err = api_for(&server).resolve_group(GROUP_ID).await.unwrap_err();
        assert!(
            err.to_string().contains(&format!(
                "No Confluence group has the ID or name \"{GROUP_ID}\""
            )),
            "{err}"
        );
    }

    #[tokio::test]
    async fn resolve_group_by_id_surfaces_other_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let err = api_for(&server).resolve_group(GROUP_ID).await.unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
    }

    #[tokio::test]
    async fn resolve_group_matches_whole_names_preferring_exact_case() {
        let server = wiremock::MockServer::start().await;
        mount_group_picker(
            &server,
            &[
                ["1", "Devs"],
                ["2", "devs"],
                ["3", "devs-team"],
                ["4", "web-devs"],
            ],
        )
        .await;
        let api = api_for(&server);
        assert_eq!(api.resolve_group("devs").await.unwrap().id, "2");
        // Surrounding whitespace is dropped before the lookup.
        let restriction = api
            .resolve_restriction("12345", "read", None, Some(" devs\n"))
            .await
            .unwrap();
        assert_eq!(restriction.subject.label(), "group devs (2)");
        assert_eq!(api.resolve_group("Devs").await.unwrap().id, "1");
        // No exact match: the one that differs only in case.
        assert_eq!(api.resolve_group("WEB-DEVS").await.unwrap().id, "4");
        // A substring of names is not a name.
        let err = api.resolve_group("dev").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("No Confluence group has the name \"dev\""),
            "{err}"
        );
        assert!(err.to_string().contains("group search"), "{err}");
        // Two that differ from it only in case.
        let err = api.resolve_group("DEVS").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("2 Confluence groups are named \"DEVS\": Devs (1), devs (2)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn resolve_restriction_rejects_an_empty_group_without_sending() {
        let server = wiremock::MockServer::start().await;
        let api = api_for(&server);
        for group in ["", "  "] {
            let err = api
                .resolve_restriction("12345", "read", None, Some(group))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Invalid group"), "{err}");
        }
        assert!(sent(&server).await.is_empty());
    }

    #[test]
    fn group_id_shape() {
        assert!(looks_like_group_id(GROUP_ID));
        assert!(looks_like_group_id("5F0C2E1A-3B4D-4C6E-8F9A-0B1C2D3E4F5A"));
        for not_id in [
            "devs",
            "",
            "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5",
            "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a8",
            "5f0c2e1ax3b4d-4c6e-8f9a-0b1c2d3e4f5a",
            "gf0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a",
        ] {
            assert!(!looks_like_group_id(not_id), "{not_id}");
        }
    }

    #[test]
    fn restriction_subject_labels() {
        let user = RestrictionSubject::User("acc".to_string());
        assert_eq!(user.label(), "user acc");
        assert_eq!(user.group(), None);
        let group = ConfluenceGroup {
            id: "g-1".to_string(),
            name: "devs".to_string(),
        };
        let subject = RestrictionSubject::Group(group.clone());
        assert_eq!(subject.label(), "group devs (g-1)");
        assert_eq!(subject.group(), Some(&group));
    }

    #[tokio::test]
    async fn search_groups_follows_next_links_up_to_the_limit() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("start", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "3", "name": "jira-developers"}],
                    "_links": {"context": "/wiki"}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "name": "jira-users"},
                        {"id": "2", "name": "jira-admins"}
                    ],
                    "_links": {
                        "next": "/rest/api/group/picker?next=true&query=jira&limit=2&start=2"
                    }
                })),
            )
            .with_priority(10)
            .mount(&server)
            .await;
        let api = api_for(&server);

        let all = api.search_groups("jira", 0).await.unwrap();
        let names: Vec<_> = all.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["jira-users", "jira-admins", "jira-developers"]);
        assert_eq!(all.total, 3);
        assert!(!all.has_more);
        assert_eq!(
            sent(&server).await,
            [
                "GET /wiki/rest/api/group/picker?query=jira&limit=200",
                "GET /wiki/rest/api/group/picker?next=true&query=jira&limit=2&start=2",
            ]
        );

        // Cut short inside a page, and at the end of a page with a next link.
        for limit in [1, 2] {
            let some = api.search_groups("jira", limit).await.unwrap();
            assert_eq!(some.groups.len(), limit as usize);
            assert_eq!(some.total, limit);
            assert!(some.has_more, "{limit}");
        }
        // Exactly everything there is.
        let three = api.search_groups("jira", 3).await.unwrap();
        assert_eq!(three.total, 3);
        assert!(!three.has_more);
    }

    /// A limit that falls at the end of a page reads the next page to see
    /// whether anything is left, rather than trusting the next link.
    #[tokio::test]
    async fn search_groups_at_a_page_boundary_checks_the_next_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::query_param("start", "200"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let full: Vec<_> = (0..200)
            .map(|i| serde_json::json!({"id": format!("g-{i}"), "name": format!("g{i}")}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": full,
                    "_links": {"next": "/rest/api/group/picker?query=&limit=200&start=200"}
                })),
            )
            .with_priority(10)
            .mount(&server)
            .await;
        let result = api_for(&server).search_groups("", 200).await.unwrap();
        assert_eq!(result.total, 200);
        assert!(!result.has_more);
        assert_eq!(sent(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn search_groups_stops_when_a_next_link_returns_to_the_first_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::query_param("start", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "2", "name": "b"}],
                    "_links": {"next": "/rest/api/group/picker?query=&limit=200"}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "name": "a"}],
                    "_links": {"next": "/rest/api/group/picker?query=&limit=200&start=1"}
                })),
            )
            .with_priority(10)
            .mount(&server)
            .await;
        let err = api_for(&server).search_groups("", 0).await.unwrap_err();
        assert!(
            err.to_string().contains("repeated a next-page link"),
            "{err}"
        );
        assert_eq!(sent(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn search_groups_sends_the_query_and_stops_on_a_repeated_link() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "name": "a"}],
                    "_links": {"next": "/rest/api/group/picker?start=1"}
                })),
            )
            .mount(&server)
            .await;
        let err = api_for(&server)
            .search_groups("a&b c", 0)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("repeated a next-page link"),
            "{err}"
        );
        assert_eq!(
            sent(&server).await[0],
            "GET /wiki/rest/api/group/picker?query=a%26b%20c&limit=200"
        );
    }

    #[tokio::test]
    async fn search_groups_surfaces_api_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;
        let err = api_for(&server).search_groups("", 25).await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
        assert_eq!(
            sent(&server).await,
            ["GET /wiki/rest/api/group/picker?query=&limit=26"]
        );
    }

    #[tokio::test]
    async fn restriction_requires_exactly_one_subject() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api
            .grant_content_restriction("12345", "read", None, None)
            .await
            .is_err());
        assert!(api
            .grant_content_restriction("12345", "read", Some("a"), Some("g"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn get_children_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "111", "title": "Child One"},
                        {"id": "222", "title": "Child Two"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let children = api.get_children("12345").await.unwrap();

        assert_eq!(children.len(), 2);
        assert_eq!(children[0].id, "111");
        assert_eq!(children[0].title, "Child One");
        assert_eq!(children[1].id, "222");
    }

    #[tokio::test]
    async fn get_children_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let children = api.get_children("12345").await.unwrap();
        assert!(children.is_empty());
    }

    /// A `direct-children` listing of `(id, type, status)`, linking to `next`.
    fn children_listing(entries: &[(&str, &str, &str)], next: Option<&str>) -> serde_json::Value {
        let results: Vec<_> = entries
            .iter()
            .map(|(id, content_type, status)| {
                serde_json::json!({
                    "id": id, "type": content_type, "status": status, "title": id
                })
            })
            .collect();
        match next {
            Some(next) => serde_json::json!({"results": results, "_links": {"next": next}}),
            None => serde_json::json!({"results": results}),
        }
    }

    /// Mounts `body` for GETs of `path`.
    async fn mount_get(server: &wiremock::MockServer, path: &str, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// The path of every request the server received.
    async fn requested_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    fn listing_api(server: &wiremock::MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap())
    }

    #[tokio::test]
    async fn get_children_pagination() {
        // The v2 link carries the `/wiki` context; one without it works too.
        for next in [
            "/wiki/api/v2/pages/12345/direct-children?cursor=c2",
            "/api/v2/pages/12345/direct-children?cursor=c2",
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/wiki/api/v2/pages/12345/direct-children",
                ))
                .and(wiremock::matchers::query_param("cursor", "c2"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(children_listing(&[("222", "page", "current")], None)),
                )
                .with_priority(1)
                .expect(1)
                .mount(&server)
                .await;
            mount_get(
                &server,
                "/wiki/api/v2/pages/12345/direct-children",
                children_listing(&[("111", "page", "current")], Some(next)),
            )
            .await;

            let children = listing_api(&server).get_children("12345").await.unwrap();

            let ids: Vec<_> = children.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(ids, ["111", "222"]);
            assert_eq!(children[1].parent_id.as_deref(), Some("12345"));
        }
    }

    #[tokio::test]
    async fn get_children_follows_a_link_from_an_empty_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::query_param("cursor", "c2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(children_listing(&[("222", "page", "current")], None)),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/1/direct-children",
            children_listing(&[], Some("/wiki/api/v2/pages/1/direct-children?cursor=c2")),
        )
        .await;

        let children = listing_api(&server).get_children("1").await.unwrap();

        assert_eq!(children.len(), 1);
    }

    #[tokio::test]
    async fn get_children_fails_when_a_next_link_repeats() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/1/direct-children",
            children_listing(
                &[("2", "page", "current")],
                Some("/wiki/api/v2/pages/1/direct-children?cursor=again"),
            ),
        )
        .await;

        let err = listing_api(&server).get_children("1").await.unwrap_err();

        assert!(err.to_string().contains("Incomplete listing"), "{err}");
        assert_eq!(requested_paths(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn get_children_keeps_current_content_of_every_type() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/1/direct-children",
            children_listing(
                &[
                    ("2", "page", "current"),
                    ("3", "folder", "current"),
                    ("4", "page", "draft"),
                    ("5", "whiteboard", "current"),
                    ("6", "page", "archived"),
                ],
                None,
            ),
        )
        .await;

        let children = listing_api(&server).get_children("1").await.unwrap();

        let found: Vec<_> = children
            .iter()
            .map(|c| (c.id.as_str(), c.content_type.as_str()))
            .collect();
        assert_eq!(found, [("2", "page"), ("3", "folder"), ("5", "whiteboard")]);
    }

    #[tokio::test]
    async fn get_children_accepts_the_id_of_a_folder() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/folders/9/direct-children",
            children_listing(&[("2", "page", "current")], None),
        )
        .await;

        let children = listing_api(&server).get_children("9").await.unwrap();

        assert_eq!(children.len(), 1);
        assert_eq!(
            requested_paths(&server).await,
            [
                "/wiki/api/v2/pages/9/direct-children",
                "/wiki/api/v2/folders/9/direct-children",
            ]
        );
    }

    #[tokio::test]
    async fn get_children_of_unknown_content_reports_not_found() {
        let server = wiremock::MockServer::start().await;

        let err = listing_api(&server).get_children("9").await.unwrap_err();

        assert!(err.to_string().contains("404"), "{err}");
        assert_eq!(requested_paths(&server).await.len(), TREE_COLLECTIONS.len());
    }

    #[tokio::test]
    async fn get_children_does_not_try_other_types_after_another_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let err = listing_api(&server).get_children("9").await.unwrap_err();

        assert!(err.to_string().contains("403"), "{err}");
        assert_eq!(requested_paths(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn get_children_of_an_unsupported_type_fails_without_a_request() {
        let server = wiremock::MockServer::start().await;

        let err = listing_api(&server)
            .get_children_of("9", "hologram")
            .await
            .unwrap_err();

        assert!(err.to_string().contains("hologram"), "{err}");
        assert!(requested_paths(&server).await.is_empty());
    }

    #[tokio::test]
    async fn get_space_roots_includes_content_without_a_parent() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/spaces",
            serde_json::json!({"results": [{"id": "55"}]}),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/spaces/55/pages",
            serde_json::json!({"results": [{"id": "1", "title": "Home"}]}),
        )
        .await;
        // The v1 search links onwards without the `/wiki` context.
        wiremock::Mock::given(wiremock::matchers::query_param("cursor", "c2"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [
                    {"id": "4", "type": "database", "title": "D", "status": "current",
                     "ancestors": []}
                ]}),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            "/wiki/rest/api/content/search",
            serde_json::json!({
                "results": [
                    {"id": "2", "type": "folder", "title": "Root folder", "status": "current",
                     "ancestors": []},
                    {"id": "3", "type": "folder", "title": "Nested", "status": "current",
                     "ancestors": [{"id": "1"}]},
                    {"id": "5", "type": "folder", "title": "Unknown", "status": "current"}
                ],
                "_links": {"next": "/rest/api/content/search?cursor=c2"}
            }),
        )
        .await;

        let roots = listing_api(&server).get_space_roots("EN\"G").await.unwrap();

        let found: Vec<_> = roots
            .iter()
            .map(|c| (c.id.as_str(), c.content_type.as_str()))
            .collect();
        assert_eq!(found, [("1", "page"), ("2", "folder"), ("4", "database")]);
        let requests = server.received_requests().await.unwrap();
        let search: Vec<_> = requests[2].url.query_pairs().into_owned().collect();
        assert_eq!(
            search[0],
            (
                "cql".to_string(),
                "space=\"EN\\\"G\" and type in (folder,whiteboard,database,embed)".to_string()
            )
        );
        assert_eq!(search[1], ("expand".to_string(), "ancestors".to_string()));
    }

    #[tokio::test]
    async fn get_space_root_pages_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("depth", "root"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "111", "title": "Top One", "status": "current"},
                        {"id": "222", "title": "Top Two", "status": "draft", "parentId": null}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let pages = api.get_space_root_pages("98765").await.unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].id, "111");
        assert_eq!(pages[0].status, "current");
        assert_eq!(pages[1].status, "draft");
    }

    #[tokio::test]
    async fn get_space_root_pages_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let pages = api.get_space_root_pages("98765").await.unwrap();
        assert!(pages.is_empty());
    }

    #[tokio::test]
    async fn get_space_root_pages_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/99999/pages"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_space_root_pages("99999").await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn get_space_root_pages_pagination() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "111", "title": "A", "status": "current"}],
                    "_links": {
                        "next": "/wiki/api/v2/spaces/98765/pages?depth=root&cursor=page2"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("cursor", "page2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "222", "title": "B", "status": "current"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let pages = api.get_space_root_pages("98765").await.unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].id, "111");
        assert_eq!(pages[1].id, "222");
    }

    #[tokio::test]
    async fn get_children_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99999/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_children("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Mounts a two-response listing at `at`, each holding one of `entries`,
    /// both asked for at the largest page size.
    async fn mount_two_pages(
        server: &wiremock::MockServer,
        at: &str,
        entries: [serde_json::Value; 2],
    ) {
        let [first, second] = entries;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(at))
            .and(wiremock::matchers::query_param("limit", "250"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [first],
                    "_links": {"next": format!("{at}?limit=250&cursor=two")}
                })),
            )
            .expect(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(at))
            .and(wiremock::matchers::query_param("cursor", "two"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [second] })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_limit_of_zero_lists_every_space() {
        let server = wiremock::MockServer::start().await;
        let space = |id: &str| serde_json::json!({"id": id, "key": "K", "name": "N"});
        mount_two_pages(&server, "/wiki/api/v2/spaces", [space("1"), space("2")]).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let page = ConfluenceApi::new(client)
            .list_spaces(&[], None, None, None, 0)
            .await
            .unwrap();
        let ids: Vec<_> = page.results.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn a_limit_of_zero_lists_every_page_of_a_space() {
        let server = wiremock::MockServer::start().await;
        let entry = |id: &str| serde_json::json!({"id": id, "title": "T", "status": "current"});
        mount_two_pages(
            &server,
            "/wiki/api/v2/spaces/98765/pages",
            [entry("1"), entry("2")],
        )
        .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let page = ConfluenceApi::new(client)
            .list_space_pages("98765", None, None, None, 0)
            .await
            .unwrap();
        let ids: Vec<_> = page.results.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn a_limit_of_zero_lists_every_attachment() {
        let server = wiremock::MockServer::start().await;
        let entry = |id: &str| serde_json::json!({"id": id, "title": "a.txt"});
        mount_two_pages(
            &server,
            "/wiki/api/v2/pages/12345/attachments",
            [entry("att1"), entry("att2")],
        )
        .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let page = ConfluenceApi::new(client)
            .list_attachments("12345", None, 0)
            .await
            .unwrap();
        let ids: Vec<_> = page.results.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["att1", "att2"]);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn listing_the_drafts_of_a_space_is_refused_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for status in ["draft", "DRAFT", "current, draft"] {
            let err = api
                .list_space_pages("98765", Some(status), None, None, 25)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("cannot list the drafts"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_space_key_reports_a_failed_lookup() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/unknown"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = format!("{:#}", api.resolve_space_key("unknown").await.unwrap_err());
        assert!(
            err.contains("Failed to look up the key of Confluence space unknown"),
            "{err}"
        );
        assert!(err.contains("HTTP 404: Not Found"), "{err}");
    }

    // ── get_page_comments ─────────────────────────────────────────

    #[tokio::test]
    async fn get_page_comments_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "100",
                            "version": {
                                "authorId": "user-abc",
                                "createdAt": "2026-04-01T10:00:00.000Z"
                            },
                            "body": {
                                "atlas_doc_format": {
                                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                                }
                            }
                        },
                        {
                            "id": "101",
                            "version": {
                                "authorId": "user-def",
                                "createdAt": "2026-04-02T14:00:00.000Z"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();

        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, "100");
        assert_eq!(comments[0].author, "user-abc");
        assert!(comments[0].body_adf.is_some());
        assert_eq!(comments[1].id, "101");
        assert!(comments[1].body_adf.is_none());
    }

    #[tokio::test]
    async fn get_page_comments_malformed_adf_body() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "100",
                            "version": {
                                "authorId": "user-abc",
                                "createdAt": "2026-04-01T10:00:00.000Z"
                            },
                            "body": {
                                "atlas_doc_format": {
                                    "value": "{ invalid json }"
                                }
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();

        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, "100");
        // Malformed ADF silently becomes None
        assert!(comments[0].body_adf.is_none());
    }

    #[tokio::test]
    async fn get_page_comments_missing_version() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "100"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();

        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "");
        assert_eq!(comments[0].created, "");
        assert!(comments[0].body_adf.is_none());
    }

    #[tokio::test]
    async fn get_page_comments_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();
        assert!(comments.is_empty());
    }

    #[tokio::test]
    async fn get_page_comments_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99999/footer-comments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_page_comments("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_page_comments_with_pagination() {
        let server = wiremock::MockServer::start().await;

        // First page returns one comment with a next link.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "100",
                            "version": {
                                "authorId": "user-abc",
                                "createdAt": "2026-04-01T10:00:00.000Z"
                            },
                            "body": {
                                "atlas_doc_format": {
                                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                                }
                            }
                        }
                    ],
                    "_links": {
                        "next": "/wiki/api/v2/pages/12345/footer-comments?body-format=atlas_doc_format&cursor=page2"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        // Second page returns another comment with no next link.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .and(wiremock::matchers::query_param("cursor", "page2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "101",
                            "version": {
                                "authorId": "user-def",
                                "createdAt": "2026-04-02T14:00:00.000Z"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();

        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].id, "100");
        assert_eq!(comments[0].author, "user-abc");
        assert!(comments[0].body_adf.is_some());
        assert_eq!(comments[1].id, "101");
        assert_eq!(comments[1].author, "user-def");
    }

    /// A response may be empty and still link onwards.
    #[tokio::test]
    async fn get_page_comments_follows_the_next_link_of_an_empty_page() {
        let server = wiremock::MockServer::start().await;
        mock_listing_pages(
            &server,
            "/wiki/api/v2/pages/12345/footer-comments",
            serde_json::json!({"id": "9"}),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, "9");
    }

    #[tokio::test]
    async fn get_labels_and_versions_follow_the_next_link_of_an_empty_page() {
        let server = wiremock::MockServer::start().await;
        mock_listing_pages(
            &server,
            "/wiki/api/v2/pages/12345/labels",
            serde_json::json!({"id": "1", "name": "n", "prefix": "global"}),
        )
        .await;
        mock_listing_pages(
            &server,
            "/wiki/api/v2/pages/12345/versions",
            serde_json::json!({"number": 3}),
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert_eq!(api.get_labels("12345").await.unwrap().len(), 1);
        let (versions, truncated) = api.list_page_versions("12345", None, 0).await.unwrap();
        assert_eq!((versions.len(), truncated), (1, false));
    }

    /// Mounts a listing whose first response is empty and links to a second one
    /// holding `entry`.
    async fn mock_listing_pages(
        server: &wiremock::MockServer,
        route: &str,
        entry: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .and(wiremock::matchers::query_param("cursor", "two"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [entry]})),
            )
            .with_priority(1)
            .expect(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [],
                    "_links": {"next": format!("{route}?cursor=two")}
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn listings_fail_on_a_repeated_next_link() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [],
                    "_links": {"next": "/wiki/api/v2/pages/12345/direct-children?cursor=same"}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for err in [
            api.get_page_comments("12345").await.unwrap_err(),
            api.get_labels("12345").await.unwrap_err(),
            api.list_page_versions("12345", None, 0).await.unwrap_err(),
        ] {
            assert!(
                err.to_string().contains("repeated a next-page link"),
                "{err}"
            );
        }
    }

    /// An edited comment is listed by its latest version; who wrote it, and
    /// when, comes from the first.
    #[tokio::test]
    async fn edited_comments_keep_their_author_and_creation_time() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "resolutionStatus": "open", "version": {
                            "number": 3, "authorId": "editor",
                            "createdAt": "2026-05-03T10:00:00Z"}},
                        {"id": "2", "version": {
                            "number": 1, "authorId": "other",
                            "createdAt": "2026-05-02T10:00:00Z"}}
                    ]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/footer-comments/1/versions/1",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "number": 1, "authorId": "author", "createdAt": "2026-05-01T10:00:00Z"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let comments = api.get_page_comments("12345").await.unwrap();

        let edited = &comments[0];
        assert_eq!(edited.author, "author");
        assert_eq!(edited.created, "2026-05-01T10:00:00Z");
        assert_eq!(edited.version, Some(3));
        assert_eq!(edited.updated.as_deref(), Some("2026-05-03T10:00:00Z"));
        assert_eq!(edited.updated_by.as_deref(), Some("editor"));
        assert_eq!(edited.resolution_status.as_deref(), Some("open"));
        assert_eq!(comments[1].author, "other");
        assert!(comments[1].updated.is_none());
        assert!(comments[1].resolution_status.is_none());
    }

    #[tokio::test]
    async fn resolving_a_reply_is_refused_without_a_write() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "parentCommentId": "1",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for (resolved, done) in [(true, "resolved"), (false, "reopened")] {
            let err = api
                .set_inline_comment_resolved("2", resolved)
                .await
                .unwrap_err();
            let expected = format!("can be {done}. Use comment 1");
            assert!(err.to_string().contains(&expected), "{err}");
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET));
    }

    #[tokio::test]
    async fn editing_a_comment_changed_since_it_was_read_is_refused() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 3}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"version": {"number": 4}}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = crate::atlassian::adf_validated::markdown_to_validated_adf("new").unwrap();
        let err = api
            .update_page_comment("555", CommentKind::Footer, &adf, Some(2))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at version 3, not 2"), "{err}");
        api.update_page_comment("555", CommentKind::Footer, &adf, Some(3))
            .await
            .unwrap();
    }

    // ── add_page_comment ──────────────────────────────────────────

    #[tokio::test]
    async fn add_page_comment_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "200"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let id = api.add_page_comment("12345", &adf).await.unwrap();
        assert_eq!(id.as_deref(), Some("200"));
    }

    #[tokio::test]
    async fn add_page_comment_succeeds_when_the_response_names_no_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        // The comment was made, so a missing ID is no failure to retry.
        let id = mock_confluence_api(&server)
            .add_page_comment("12345", &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        assert_eq!(id, None);
    }

    #[tokio::test]
    async fn add_page_comment_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let err = api.add_page_comment("12345", &adf).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn add_page_comment_500_with_panel_expand_diagnoses() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(500).set_body_string("Internal Server Error"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::trust(adf_with_panel_expand());
        let err = api.add_page_comment("12345", &adf).await.unwrap_err();
        // The diagnosis is under what is said of a create answered 500.
        let msg = format!("{err:#}");
        assert!(msg.contains("HTTP 500"), "missing status in: {msg}");
        assert!(
            msg.contains("Diagnosis:"),
            "missing Diagnosis line in: {msg}"
        );
        assert!(msg.contains("`expand`"), "missing child name in: {msg}");
        assert!(msg.contains("`panel`"), "missing parent name in: {msg}");
        assert!(msg.contains("Hint:"), "missing Hint line in: {msg}");
    }

    // ── update / delete / resolve comment ─────────────────────────

    #[tokio::test]
    async fn update_page_comment_fetches_version_then_puts() {
        let server = wiremock::MockServer::start().await;
        // GET current version.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "555",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        // PUT the new body with version 4.
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "version": {"number": 4, "message": null},
                "body": {"representation": "atlas_doc_format", "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}
            })))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "555"})))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        api.update_page_comment("555", CommentKind::Footer, &adf, None)
            .await
            .unwrap();
    }

    /// A comment fetch without `version.number` can't produce the next version,
    /// so the update fails loudly rather than guessing.
    #[tokio::test]
    async fn update_page_comment_without_version_number_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let err = api
            .update_page_comment("555", CommentKind::Footer, &adf, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing version.number"));
    }

    #[tokio::test]
    async fn update_page_comment_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 1}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let adf = ValidatedAdfDocument::empty();
        let err = api
            .update_page_comment("555", CommentKind::Footer, &adf, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    /// Answers the reads a delete of `segment` comment `id` makes: the
    /// comment, and its replies, of which it has none.
    async fn mount_deletable_comment(server: &wiremock::MockServer, segment: &str, id: &str) {
        let route = format!("/wiki/api/v2/{segment}/{id}");
        crate::test_support::mount_delete_target(server, &route, serde_json::json!({"id": id}))
            .await;
        crate::test_support::mount_delete_target(
            server,
            &format!("{route}/children"),
            serde_json::json!({"results": []}),
        )
        .await;
    }

    #[tokio::test]
    async fn delete_page_comment_success() {
        let server = wiremock::MockServer::start().await;
        mount_deletable_comment(&server, "inline-comments", "555").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api
            .delete_page_comment("555", CommentKind::Inline, OnReplies::Refuse(None))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn delete_page_comment_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_deletable_comment(&server, "footer-comments", "999").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .delete_page_comment("999", CommentKind::Footer, OnReplies::Refuse(None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn set_inline_comment_resolved_sends_the_flag_and_no_body() {
        // A body sent back as read would store media in the trash as
        // `UNKNOWN_ATTACHMENT` (rust-works/jiraiya#580).
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": "{\"orig\":true}"}}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "version": {"number": 3, "message": null},
                "resolved": true
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        api.set_inline_comment_resolved("555", true).await.unwrap();
    }

    #[tokio::test]
    async fn set_inline_comment_resolved_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .set_inline_comment_resolved("555", false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Inline comment 555 does not exist, or you cannot see it, so nothing was changed"
        );
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    // ── get_labels ────────────────────────────────────────────────

    #[tokio::test]
    async fn get_labels_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "name": "architecture", "prefix": "global"},
                        {"id": "2", "name": "draft", "prefix": "global"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let labels = api.get_labels("12345").await.unwrap();

        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].name, "architecture");
        assert_eq!(labels[0].prefix, "global");
        assert_eq!(labels[1].name, "draft");
    }

    #[tokio::test]
    async fn get_labels_with_pagination() {
        let server = wiremock::MockServer::start().await;

        // First page returns one label with a next link.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "name": "architecture", "prefix": "global"}
                    ],
                    "_links": {
                        "next": "/wiki/api/v2/pages/12345/labels?cursor=page2"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        // Second page returns another label with no next link.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .and(wiremock::matchers::query_param("cursor", "page2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "2", "name": "draft", "prefix": "global"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let labels = api.get_labels("12345").await.unwrap();

        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].name, "architecture");
        assert_eq!(labels[1].name, "draft");
    }

    #[tokio::test]
    async fn get_labels_empty() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let labels = api.get_labels("12345").await.unwrap();
        assert!(labels.is_empty());
    }

    #[tokio::test]
    async fn get_labels_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999/labels"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_labels("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── add_labels ────────────────────────────────────────────────

    #[tokio::test]
    async fn add_labels_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"prefix": "global", "name": "architecture", "id": "1"},
                        {"prefix": "global", "name": "draft", "id": "2"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let result = api
            .add_labels("12345", &["architecture".to_string(), "draft".to_string()])
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn add_labels_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/99999/label",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .add_labels("99999", &["test".to_string()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn add_labels_refuses_a_name_that_would_become_several() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        for bad in ["two words", "a,b", "tab\there", "", "  "] {
            let labels = ["fine".to_string(), bad.to_string()];
            let error = api.add_labels("12345", &labels).await.unwrap_err();
            assert!(
                error.to_string().starts_with("Invalid label name"),
                "{bad:?}: {error}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_refuses_every_character_confluence_forbids() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        // Each refused by Confluence Cloud with `label.contains.invalid.chars`,
        // except NUL, which it fails on with an HTTP 500.
        let forbidden = "!#&()*.:;<>?@[]^\t\n\r\u{b}\u{c}\u{1c}\u{1f}\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{3000}\0";
        for c in forbidden.chars() {
            let labels = ["fine".to_string(), format!("a{c}b")];
            let error = api.add_labels("12345", &labels).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Invalid label name {:?} (has {c:?}): Confluence does not allow any of \
                     ! # & ( ) * . : ; < > ? @ [ ] ^, NUL, or whitespace other than a space in \
                     a label. Nothing was added.",
                    format!("a{c}b")
                ),
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_names_every_label_it_refuses() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels = ["good", "inv:colon", "a&b&c.d", "two words", "x,y", "ok"].map(String::from);

        let error = ConfluenceApi::new(client)
            .add_labels("12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "Invalid label names \"two words\", \"x,y\": Confluence splits a label at spaces and \
             commas, so it would add several. Join the words with \"-\" or \"_\", or list the \
             labels separately. Invalid label names \"inv:colon\" (has ':'), \"a&b&c.d\" (has \
             '&', '.'): Confluence does not allow any of ! # & ( ) * . : ; < > ? @ [ ] ^, NUL, \
             or whitespace other than a space in a label. Nothing was added."
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_refuses_nul_wherever_it_is() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        // Confluence fails on a leading or inner NUL with an HTTP 500, and drops
        // a trailing one from the name it stores.
        for bad in ["\0ab", "a\0b", "ab\0", "\0"] {
            let labels = ["fine".to_string(), bad.to_string()];
            let error = api.add_labels("12345", &labels).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("Invalid label name {bad:?} (has '\\0'): ")),
                "{bad:?}: {error}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn quoted_label_cuts_a_long_name_short() {
        assert_eq!(quoted_label("draft"), "\"draft\"");
        assert_eq!(
            quoted_label(&"日".repeat(40)),
            format!("\"{}\"", "日".repeat(40))
        );
        assert_eq!(
            quoted_label(&"日".repeat(41)),
            format!("\"{}…\"", "日".repeat(40))
        );
        assert_eq!(
            quoted_label(&format!("{}a\0b", "x".repeat(38))),
            format!("\"{}a\\0…\"", "x".repeat(38))
        );
    }

    #[tokio::test]
    async fn add_labels_does_not_measure_a_name_it_would_split() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        // Two labels of 200 to Confluence, not one of 401.
        let labels = [format!("{} {}", "a".repeat(200), "b".repeat(200))];

        let error = ConfluenceApi::new(client)
            .add_labels("12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("Confluence splits a label"), "{error}");
        assert!(!error.contains("long)"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn label_length_counts_utf16_units_of_the_lowercased_name() {
        assert_eq!(label_length("abc"), 3);
        assert_eq!(label_length("ABC"), 3);
        // Neither bytes nor characters.
        assert_eq!(label_length("é"), 1);
        assert_eq!(label_length("日本"), 2);
        assert_eq!(label_length("😀"), 2);
        // `İ` lowercases to `i` and a combining dot.
        assert_eq!(label_length("İ"), 2);
    }

    #[tokio::test]
    async fn add_labels_refuses_a_name_longer_than_confluence_allows() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        // Each one over the limit as Confluence Cloud counts it, refused there
        // with `label.name.is.too.long`.
        let too_long = [
            ("a".repeat(256), 256),
            ("A".repeat(256), 256),
            ("é".repeat(256), 256),
            ("日".repeat(256), 256),
            ("😀".repeat(128), 256),
            (format!("{}ab", "😀".repeat(127)), 256),
            ("İ".repeat(128), 256),
        ];
        for (bad, length) in &too_long {
            let labels = ["fine".to_string(), bad.clone()];
            let error = api.add_labels("12345", &labels).await.unwrap_err();
            let quoted = format!("{}…", bad.chars().take(40).collect::<String>());
            assert_eq!(
                error.to_string(),
                format!(
                    "Invalid label name {quoted:?} ({length} long): Confluence allows at most 255 \
                     characters in a label, counting one outside the Basic Multilingual Plane \
                     (such as an emoji) as two. Nothing was added."
                ),
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_sends_a_name_as_long_as_confluence_allows() {
        let server = wiremock::MockServer::start().await;
        // Each accepted by Confluence Cloud: 255 UTF-16 units once lowercased,
        // however many bytes or characters that is.
        let longest = [
            "a".repeat(255),
            "é".repeat(255),
            "日".repeat(255),
            format!("{}a", "😀".repeat(127)),
            "İ".repeat(127),
        ];
        let body: Vec<_> = longest
            .iter()
            .map(|name| serde_json::json!({"prefix": "global", "name": name}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_json(serde_json::Value::Array(
                body,
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let added = ConfluenceApi::new(client)
            .add_labels("12345", &longest)
            .await
            .unwrap();

        assert_eq!(added.len(), longest.len());
    }

    #[tokio::test]
    async fn add_labels_names_every_kind_of_bad_label_at_once() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let long = "x".repeat(300);
        let labels = ["good", "two words", "nul\0", long.as_str()].map(String::from);

        let error = ConfluenceApi::new(client)
            .add_labels("12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            format!(
                "Invalid label name \"two words\": Confluence splits a label at spaces and \
                 commas, so it would add several. Join the words with \"-\" or \"_\", or list \
                 the labels separately. Invalid label name \"nul\\0\" (has '\\0'): Confluence \
                 does not allow any of ! # & ( ) * . : ; < > ? @ [ ] ^, NUL, or whitespace other \
                 than a space in a label. Invalid label name \"{}…\" (300 long): Confluence \
                 allows at most 255 characters in a label, counting one outside the Basic \
                 Multilingual Plane (such as an emoji) as two. Nothing was added.",
                "x".repeat(40)
            )
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_sends_the_characters_confluence_accepts() {
        let server = wiremock::MockServer::start().await;
        // Each accepted by Confluence Cloud, including the no-break spaces.
        let accepted = [
            "a-b",
            "a_b",
            "a/b",
            "a+b",
            "a=b",
            "a$b%c",
            "a'b\"c",
            "a\\b",
            "a{b}c",
            "a|b~c",
            "a`b",
            "café",
            "日本",
            "a\u{a0}b",
            "a\u{2007}b",
            "a\u{202f}b",
            "a\u{85}b",
        ]
        .map(String::from);
        let body: Vec<_> = accepted
            .iter()
            .map(|name| serde_json::json!({"prefix": "global", "name": name}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_json(serde_json::Value::Array(
                body,
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let added = ConfluenceApi::new(client)
            .add_labels("12345", &accepted)
            .await
            .unwrap();

        assert_eq!(added.len(), accepted.len());
    }

    #[tokio::test]
    async fn add_labels_sends_the_control_characters_confluence_accepts() {
        let server = wiremock::MockServer::start().await;
        // Each accepted and stored as sent by Confluence Cloud: the control and
        // format characters other than NUL and whitespace.
        let accepted = [
            "a\u{1}b",
            "a\u{8}b",
            "a\u{e}b",
            "a\u{1b}b",
            "a\u{7f}b",
            "a\u{80}b",
            "a\u{9f}b",
            "a\u{ad}b",
            "a\u{200b}b",
            "a\u{feff}b",
            "a\u{ffff}b",
        ]
        .map(String::from);
        let body: Vec<_> = accepted
            .iter()
            .map(|name| serde_json::json!({"prefix": "global", "name": name}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_json(serde_json::Value::Array(
                body,
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let added = ConfluenceApi::new(client)
            .add_labels("12345", &accepted)
            .await
            .unwrap();

        assert_eq!(added.len(), accepted.len());
    }

    #[tokio::test]
    async fn add_labels_returns_the_names_as_stored() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            // Surrounding whitespace and repeats are not sent.
            .and(wiremock::matchers::body_json(serde_json::json!([
                {"prefix": "global", "name": "Draft"},
                {"prefix": "global", "name": "Unlisted"}
            ])))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"prefix": "global", "name": "earlier", "id": "1"},
                        {"prefix": "global", "name": "draft", "id": "2"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels = [" Draft", "draft\u{3000}", "\tUnlisted\u{b}"].map(String::from);

        let added = ConfluenceApi::new(client)
            .add_labels("12345", &labels)
            .await
            .unwrap();

        // A name past the end of the response is lowercased, as stored ones are.
        assert_eq!(added, ["draft", "unlisted"]);
    }

    /// rust-works/jiraiya#582: the removal in flight is waited for, and no
    /// further label is tried.
    #[tokio::test]
    async fn a_cancelled_removal_tries_no_more_labels_and_says_what_happened() {
        use crate::atlassian::interrupt::test_support::CancelOnRequest;
        use crate::atlassian::interrupt::{self, Cancelled};

        let server = wiremock::MockServer::start().await;
        let token = tokio_util::sync::CancellationToken::new();
        wiremock::Mock::given(wiremock::matchers::query_param("name", "missing"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::query_param("name", "b"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: wiremock::ResponseTemplate::new(204),
            })
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels = ["missing", "b", "c", "d"].map(String::from);

        let api = ConfluenceApi::new(client);
        let err = interrupt::scope(token, api.remove_labels("12345", &labels))
            .await
            .unwrap_err();

        let detail = err.downcast::<Cancelled>().unwrap().0;
        assert!(
            detail.starts_with(
                "The request was cancelled, so jiraiya sent no further request: removed 1 of 4 \
                 label(s) from page 12345. Removed: b. Not removed: missing: "
            ),
            "{detail}"
        );
        assert!(detail.ends_with(". Not tried: c, d"), "{detail}");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    /// rust-works/jiraiya#582: no further batch of labels is sent.
    #[tokio::test]
    async fn a_cancelled_add_sends_no_further_batch_and_names_the_labels_added() {
        use crate::atlassian::interrupt::test_support::CancelOnRequest;
        use crate::atlassian::interrupt::{self, Cancelled};

        let server = wiremock::MockServer::start().await;
        let token = tokio_util::sync::CancellationToken::new();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            })
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels: Vec<String> = (1..=45).map(|n| format!("l{n}")).collect();

        let api = ConfluenceApi::new(client);
        let err = interrupt::scope(token, api.add_labels("12345", &labels))
            .await
            .unwrap_err();

        let detail = err.downcast::<Cancelled>().unwrap().0;
        assert!(
            detail.starts_with(
                "The request was cancelled, so jiraiya sent no further request: sent the first \
                 20 of 45 labels to content 12345 (l1, l2, "
            ),
            "{detail}"
        );
        assert!(
            detail.ends_with("l19, l20); the other 25 were not sent"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn a_failed_later_label_batch_says_how_many_were_sent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels: Vec<String> = (1..=25).map(|n| format!("l{n}")).collect();

        let err = ConfluenceApi::new(client)
            .add_labels("12345", &labels)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Failed to add labels after the first 20 were sent"
        );
    }

    #[test]
    fn each_sent_removal_says_what_became_of_the_content() {
        for (removal, report) in [
            (ContentRemoval::Trash, "Moved page 1 to the trash from here"),
            (
                ContentRemoval::TrashThenPurge,
                "Moved page 1 to the trash from here, then purged it (deleted permanently)",
            ),
            (
                ContentRemoval::Purge,
                "Purged page 1 from the trash from here (deleted permanently)",
            ),
            (ContentRemoval::Discard, "Discarded page 1 from here"),
        ] {
            assert_eq!(removal.done("page 1", " from here"), report);
        }
    }

    #[tokio::test]
    async fn an_add_already_cancelled_sends_nothing() {
        use crate::atlassian::interrupt::{self, test_support::cancelled, Cancelled};

        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let api = ConfluenceApi::new(client);
        let err = interrupt::scope(cancelled(), api.add_labels("12345", &["a".to_string()]))
            .await
            .unwrap_err();

        assert_eq!(
            err.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled before anything was submitted"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_labels_tries_every_name_and_says_what_happened() {
        let server = wiremock::MockServer::start().await;
        for (name, status) in [("a", 204), ("missing", 404), ("c", 204)] {
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::query_param("name", name))
                .respond_with(wiremock::ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels = ["a", " missing", "c", "A"].map(String::from);

        let error = ConfluenceApi::new(client)
            .remove_labels("12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.starts_with(
                "Removed 2 of 3 label(s) from page 12345. Removed: a, c. Not removed: missing: "
            ),
            "{error}"
        );
        assert!(error.contains("404"), "{error}");
    }

    #[tokio::test]
    async fn remove_labels_says_when_none_was_removed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .expect(2)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let labels = ["a", "b"].map(String::from);

        let error = ConfluenceApi::new(client)
            .remove_labels("12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("Removed: none. Not removed: a: "), "{error}");
        assert!(error.contains("; b: "), "{error}");
    }

    // ── remove_label ──────────────────────────────────────────────

    #[tokio::test]
    async fn remove_label_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "architecture"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let result = api.remove_label("12345", "architecture").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn remove_label_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/99999/label",
            ))
            .and(wiremock::matchers::query_param("name", "missing"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.remove_label("99999", "missing").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── label struct serialization ────────────────────────────────

    #[test]
    fn confluence_label_entry_deserialization() {
        let json = r#"{"id": "1", "name": "architecture", "prefix": "global"}"#;
        let entry: ConfluenceLabelEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.id, "1");
        assert_eq!(entry.name, "architecture");
        assert_eq!(entry.prefix, "global");
    }

    #[test]
    fn confluence_add_label_entry_serialization() {
        let entry = ConfluenceAddLabelEntry {
            prefix: "global".to_string(),
            name: "test".to_string(),
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["prefix"], "global");
        assert_eq!(json["name"], "test");
    }

    // ── SinceFilter::parse ────────────────────────────────────────

    #[test]
    fn since_filter_parse_numeric() {
        assert_eq!(SinceFilter::parse("5").unwrap(), SinceFilter::Version(5));
        assert_eq!(SinceFilter::parse("0").unwrap(), SinceFilter::Version(0));
    }

    #[test]
    fn since_filter_parse_iso_date() {
        let f = SinceFilter::parse("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(f, created_at("2026-01-01T00:00:00Z"));
    }

    fn created_at(timestamp: &str) -> SinceFilter {
        SinceFilter::CreatedAt(timestamp.parse().unwrap())
    }

    // ── attachments ───────────────────────────────────────────────

    #[test]
    fn extract_cursor_extracts_value() {
        let next = "/wiki/api/v2/pages/12345/attachments?cursor=abc123&limit=25";
        assert_eq!(extract_cursor_from_next(next), Some("abc123".to_string()));
    }

    #[test]
    fn extract_cursor_returns_none_when_absent() {
        assert_eq!(
            extract_cursor_from_next("/wiki/api/v2/pages/12345/attachments?limit=25"),
            None
        );
    }

    #[test]
    fn since_filter_parse_iso_date_no_time() {
        let f = SinceFilter::parse("2026-01-01").unwrap();
        assert_eq!(f, created_at("2026-01-01T00:00:00Z"));
    }

    /// Timestamps are compared as instants, however they are written. The
    /// API's own carry milliseconds.
    #[test]
    fn since_filter_compares_instants() {
        let v = PageVersion {
            number: 1,
            created_at: "2026-05-01T10:00:00.250Z".to_string(),
            author_id: String::new(),
            message: String::new(),
            minor_edit: false,
        };
        for at_or_before in [
            "2026-05-01",
            "2026-05-01T10:00:00Z",
            "2026-05-01T10:00Z",
            "2026-05-01T10:00:00",
            "2026-05-01T21:00:00+11:00",
            "2026-05-01T05:00:00-05:00",
            "2026-05-01T10:00:00.250Z",
        ] {
            let filter = SinceFilter::parse(at_or_before).unwrap();
            assert!(filter.matches(&v), "{at_or_before}");
        }
        for after in [
            "2026-05-02",
            "2026-05-01T10:00:01Z",
            "2026-05-01T09:00:00-02:00",
            "2026-05-01T10:00:00.251Z",
        ] {
            let filter = SinceFilter::parse(after).unwrap();
            assert!(!filter.matches(&v), "{after}");
        }
        for invalid in ["2026-13-01", "2026-05-01T99:00:00Z", "last-week"] {
            let err = SinceFilter::parse(invalid).unwrap_err();
            assert!(err.to_string().contains("ISO 8601"), "{err}");
        }
    }

    #[test]
    fn since_filter_parse_trims_whitespace() {
        assert_eq!(
            SinceFilter::parse("  7  ").unwrap(),
            SinceFilter::Version(7)
        );
    }

    #[test]
    fn extract_cursor_decodes_percent_encoded() {
        assert_eq!(
            extract_cursor_from_next("/wiki/api/v2/pages/1/attachments?cursor=foo%3Dbar"),
            Some("foo=bar".to_string())
        );
    }

    #[test]
    fn since_filter_parse_empty_rejected() {
        assert!(SinceFilter::parse("").is_err());
        assert!(SinceFilter::parse("   ").is_err());
    }

    #[test]
    fn since_filter_parse_garbage_rejected() {
        assert!(SinceFilter::parse("nope").is_err());
    }

    #[test]
    fn since_filter_matches_version() {
        let v = PageVersion {
            number: 5,
            created_at: String::new(),
            author_id: String::new(),
            message: String::new(),
            minor_edit: false,
        };
        assert!(SinceFilter::Version(5).matches(&v));
        assert!(SinceFilter::Version(4).matches(&v));
        assert!(!SinceFilter::Version(6).matches(&v));
    }

    #[test]
    fn since_filter_matches_created_at() {
        let v = PageVersion {
            number: 1,
            created_at: "2026-05-01T00:00:00Z".to_string(),
            author_id: String::new(),
            message: String::new(),
            minor_edit: false,
        };
        assert!(created_at("2026-04-01T00:00:00Z").matches(&v));
        assert!(created_at("2026-05-01T00:00:00Z").matches(&v));
        assert!(!created_at("2026-06-01T00:00:00Z").matches(&v));
    }

    #[test]
    fn since_filter_created_at_treats_empty_as_too_old() {
        let v = PageVersion {
            number: 1,
            created_at: String::new(),
            author_id: String::new(),
            message: String::new(),
            minor_edit: false,
        };
        assert!(!created_at("2026-01-01T00:00:00Z").matches(&v));
    }

    // ── ConfluenceVersionEntry deserialization ────────────────────

    #[test]
    fn version_entry_deserialization_full() {
        let json = r#"{
            "number": 9,
            "createdAt": "2026-05-08T10:23:11Z",
            "message": "Updated DB version",
            "minorEdit": false,
            "authorId": "abc-123"
        }"#;
        let entry: ConfluenceVersionEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.number, 9);
        assert_eq!(entry.created_at.as_deref(), Some("2026-05-08T10:23:11Z"));
        assert_eq!(entry.message.as_deref(), Some("Updated DB version"));
        assert_eq!(entry.minor_edit, Some(false));
        assert_eq!(entry.author_id.as_deref(), Some("abc-123"));
    }

    #[test]
    fn version_entry_deserialization_sparse() {
        let json = r#"{"number": 1}"#;
        let entry: ConfluenceVersionEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.number, 1);
        assert!(entry.created_at.is_none());
        assert!(entry.message.is_none());
        assert!(entry.minor_edit.is_none());
        assert!(entry.author_id.is_none());
    }

    // ── get_page_metadata ─────────────────────────────────────────

    #[tokio::test]
    async fn get_page_metadata_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Hello",
                    "status": "current",
                    "spaceId": "1",
                    "version": {"number": 7}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let meta = api.get_page_metadata("12345").await.unwrap();
        assert_eq!(meta.id, "12345");
        assert_eq!(meta.title, "Hello");
        assert_eq!(meta.current_version, Some(7));
    }

    #[tokio::test]
    async fn get_page_metadata_no_version() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Hello",
                    "status": "current",
                    "spaceId": "1"
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let meta = api.get_page_metadata("12345").await.unwrap();
        assert_eq!(meta.current_version, None);
    }

    #[tokio::test]
    async fn get_page_metadata_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_page_metadata("99999").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── list_page_versions ────────────────────────────────────────

    fn version_json(
        number: u32,
        created: &str,
        author: &str,
        msg: &str,
        minor: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "number": number,
            "createdAt": created,
            "message": msg,
            "minorEdit": minor,
            "authorId": author
        })
    }

    #[tokio::test]
    async fn list_page_versions_single_page() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(3, "2026-05-08T10:00:00Z", "a", "third", false),
                        version_json(2, "2026-05-07T10:00:00Z", "b", "second", true),
                        version_json(1, "2026-05-06T10:00:00Z", "c", "first", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 0).await.unwrap();
        assert_eq!(versions.len(), 3);
        assert!(!truncated);
        assert_eq!(versions[0].number, 3);
        assert_eq!(versions[0].author_id, "a");
        assert_eq!(versions[0].message, "third");
        assert!(versions[1].minor_edit);
    }

    #[tokio::test]
    async fn list_page_versions_paginates_until_exhausted() {
        let server = wiremock::MockServer::start().await;
        // First page advertises a `next` link; second page is the last.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .and(wiremock::matchers::query_param("limit", "100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(4, "2026-05-08T10:00:00Z", "a", "four", false),
                        version_json(3, "2026-05-07T10:00:00Z", "b", "three", false),
                    ],
                    "_links": {"next": "/wiki/api/v2/pages/12/versions?cursor=abc"}
                })),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .and(wiremock::matchers::query_param("cursor", "abc"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(2, "2026-05-06T10:00:00Z", "c", "two", false),
                        version_json(1, "2026-05-05T10:00:00Z", "d", "one", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 0).await.unwrap();
        assert_eq!(
            versions.iter().map(|v| v.number).collect::<Vec<_>>(),
            vec![4, 3, 2, 1]
        );
        assert!(!truncated);
    }

    #[tokio::test]
    async fn list_page_versions_limit_truncates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(5, "2026-05-09T10:00:00Z", "a", "five", false),
                        version_json(4, "2026-05-08T10:00:00Z", "b", "four", false),
                        version_json(3, "2026-05-07T10:00:00Z", "c", "three", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 2).await.unwrap();
        assert_eq!(versions.len(), 2);
        assert!(truncated, "limit reached mid-page should mark truncated");
        assert_eq!(versions[0].number, 5);
        assert_eq!(versions[1].number, 4);
    }

    #[tokio::test]
    async fn list_page_versions_limit_exact_page_with_next_truncated() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(5, "2026-05-09T10:00:00Z", "a", "five", false),
                        version_json(4, "2026-05-08T10:00:00Z", "b", "four", false),
                    ],
                    "_links": {"next": "/wiki/api/v2/pages/12/versions?cursor=z"}
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 2).await.unwrap();
        assert_eq!(versions.len(), 2);
        assert!(truncated);
    }

    #[tokio::test]
    async fn list_page_versions_since_numeric_filter() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(5, "2026-05-09T10:00:00Z", "a", "5", false),
                        version_json(4, "2026-05-08T10:00:00Z", "b", "4", false),
                        version_json(3, "2026-05-07T10:00:00Z", "c", "3", false),
                        version_json(2, "2026-05-06T10:00:00Z", "d", "2", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let filter = SinceFilter::parse("4").unwrap();
        let (versions, truncated) = api
            .list_page_versions("12", Some(&filter), 0)
            .await
            .unwrap();
        assert_eq!(
            versions.iter().map(|v| v.number).collect::<Vec<_>>(),
            vec![5, 4]
        );
        assert!(!truncated);
    }

    #[tokio::test]
    async fn list_page_versions_since_iso_filter() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(3, "2026-05-08T10:00:00Z", "a", "", false),
                        version_json(2, "2026-04-01T10:00:00Z", "b", "", false),
                        version_json(1, "2026-03-01T10:00:00Z", "c", "", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let filter = SinceFilter::parse("2026-05-01").unwrap();
        let (versions, truncated) = api
            .list_page_versions("12", Some(&filter), 0)
            .await
            .unwrap();
        assert_eq!(
            versions.iter().map(|v| v.number).collect::<Vec<_>>(),
            vec![3]
        );
        assert!(!truncated);
    }

    #[tokio::test]
    async fn list_page_versions_since_stops_pagination_early() {
        let server = wiremock::MockServer::start().await;
        // Page 1 has results that all match; page 2 includes the cutoff version.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .and(wiremock::matchers::query_param("limit", "100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(5, "2026-05-09T10:00:00Z", "a", "5", false),
                        version_json(4, "2026-05-08T10:00:00Z", "b", "4", false),
                    ],
                    "_links": {"next": "/wiki/api/v2/pages/12/versions?cursor=p2"}
                })),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .and(wiremock::matchers::query_param("cursor", "p2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(3, "2026-05-07T10:00:00Z", "c", "3", false),
                        version_json(2, "2026-04-30T10:00:00Z", "d", "2", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let filter = SinceFilter::parse("2026-05-01").unwrap();
        let (versions, truncated) = api
            .list_page_versions("12", Some(&filter), 0)
            .await
            .unwrap();
        assert_eq!(
            versions.iter().map(|v| v.number).collect::<Vec<_>>(),
            vec![5, 4, 3]
        );
        assert!(!truncated, "since cutoff is a stop, not a truncation");
    }

    #[tokio::test]
    async fn list_page_versions_tolerates_missing_optional_fields() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"number": 1}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 0).await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].number, 1);
        assert_eq!(versions[0].created_at, "");
        assert_eq!(versions[0].author_id, "");
        assert_eq!(versions[0].message, "");
        assert!(!versions[0].minor_edit);
        assert!(!truncated);
    }

    #[tokio::test]
    async fn list_page_versions_empty_result() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, truncated) = api.list_page_versions("12", None, 0).await.unwrap();
        assert!(versions.is_empty());
        assert!(!truncated);
    }

    #[tokio::test]
    async fn list_page_versions_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99999/versions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.list_page_versions("99999", None, 0).await.unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn list_page_versions_uses_limit_as_page_size_when_small() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .and(wiremock::matchers::query_param("limit", "5"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        version_json(1, "2026-05-01T00:00:00Z", "a", "", false),
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let (versions, _) = api.list_page_versions("12", None, 5).await.unwrap();
        assert_eq!(versions.len(), 1);
    }

    #[tokio::test]
    async fn upload_attachment_success() {
        use tempfile::NamedTempFile;
        use tokio::io::AsyncWriteExt;

        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .and(wiremock::matchers::header("X-Atlassian-Token", "no-check"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "att-1",
                        "title": "hello.txt",
                        "extensions": {
                            "mediaType": "text/plain",
                            "fileSize": 13,
                            "fileId": "f-1"
                        },
                        "version": {"number": 1},
                        "container": {"id": "12345"},
                        "_links": {"download": "/download/att-1"}
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut tmp = tokio::fs::File::from_std(NamedTempFile::new().unwrap().into_file());
        tmp.write_all(b"hello, world!").await.unwrap();
        tmp.flush().await.unwrap();

        // Re-create a path-backed temp file (NamedTempFile after into_file would be unlinked).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        tokio::fs::write(&path, b"hello, world!").await.unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = api
            .upload_attachment("12345", &path, None, Some("v1"), false)
            .await
            .unwrap();

        assert_eq!(attachment.id, "att-1");
        assert_eq!(attachment.title, "hello.txt");
        assert_eq!(attachment.media_type.as_deref(), Some("text/plain"));
        assert_eq!(attachment.file_size, Some(13));
        assert_eq!(attachment.version, Some(1));
        // The v1 response nests these under extensions/_links/container;
        // assert they are mapped, not silently dropped to None.
        assert_eq!(attachment.download_url.as_deref(), Some("/download/att-1"));
        assert_eq!(attachment.page_id.as_deref(), Some("12345"));
        assert_eq!(attachment.file_id.as_deref(), Some("f-1"));
    }

    #[tokio::test]
    async fn update_attachment_posts_new_version_to_data_endpoint() {
        let server = wiremock::MockServer::start().await;
        // The `.../data` endpoint returns a bare Content object (no `results`).
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .and(wiremock::matchers::header("X-Atlassian-Token", "no-check"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "hello.txt",
                    "extensions": {"mediaType": "text/plain", "fileSize": 20, "fileId": "f-1"},
                    "version": {"number": 2},
                    "container": {"id": "12345"},
                    "_links": {"download": "/download/att-1"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        tokio::fs::write(&path, b"hello, world! again")
            .await
            .unwrap();

        crate::test_support::mount_attachment_on_page(&server, "att-1", "12345", "hello.txt").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = api
            .update_attachment("12345", "att-1", &path, None, Some("v2"), true)
            .await
            .unwrap();
        assert_eq!(attachment.id, "att-1");
        assert_eq!(attachment.version, Some(2));
    }

    #[tokio::test]
    async fn update_attachment_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        tokio::fs::write(&path, b"data").await.unwrap();

        crate::test_support::mount_attachment_on_page(&server, "att-1", "12345", "hello.txt").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .update_attachment("12345", "att-1", &path, None, None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── attachment names and update targets ───────────────────────

    /// Mounts attachment `att-1` as `attachment` and page 12345's attachment
    /// list as `results`, then the upload endpoints answering `stored`.
    async fn mount_update(
        server: &wiremock::MockServer,
        attachment: serde_json::Value,
        results: serde_json::Value,
        stored: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(attachment))
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(stored))
            .mount(server)
            .await;
    }

    fn a_txt() -> serde_json::Value {
        serde_json::json!({"id": "att-1", "title": "a.txt", "pageId": "12345"})
    }

    fn b_txt() -> serde_json::Value {
        serde_json::json!({"id": "att-2", "title": "b.txt", "pageId": "12345"})
    }

    /// A local file called `name`, kept alive by the returned directory.
    fn local_file(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, b"new bytes").unwrap();
        (dir, path)
    }

    fn api_for(server: &wiremock::MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    // ── uploads to a draft (rust-works/jiraiya#531) ───────────────

    /// What Confluence answers an upload to a draft that does not say so.
    const NO_CURRENT_CONTENT: &str = "No content found with id : ContentId{id=12345} and \
                                      status [current], there is a content object with status : \
                                      draft";

    /// Mounts page 12345, with no attachments, whose status reads as `status`
    /// (`None` for reads answered 404). An upload that says `status=draft` is
    /// answered `as_draft`, and any other 404.
    async fn mount_draft_upload(
        server: &wiremock::MockServer,
        status: Option<&str>,
        as_draft: wiremock::ResponseTemplate,
    ) {
        use wiremock::matchers::{method, path, query_param};
        crate::test_support::mount_page_attachments(server, "12345", serde_json::json!([])).await;
        if let Some(status) = status {
            wiremock::Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(content_reading(status))
                .mount(server)
                .await;
        }
        wiremock::Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .and(query_param("status", "draft"))
            .and(wiremock::matchers::header("X-Atlassian-Token", "no-check"))
            .respond_with(as_draft)
            .with_priority(1)
            .mount(server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string(NO_CURRENT_CONTENT))
            .mount(server)
            .await;
    }

    const UPLOAD: &str = "POST /wiki/rest/api/content/12345/child/attachment";
    /// The read of page 12345's status.
    const STATUS_READ: &str = "GET /wiki/api/v2/pages/12345";
    /// The v1 read of content 12345, made when v2 does not answer with it.
    const V1_READ: &str = "GET /wiki/rest/api/content/12345?expand=space&status=any";
    /// The v2 read made after [`STATUS_READ`] for what is no page.
    const BLOG_STATUS_READ: &str = "GET /wiki/api/v2/blogposts/12345";
    const NAME_CHECK: &str = "GET /wiki/api/v2/pages/12345/attachments?limit=250";

    #[tokio::test]
    async fn an_upload_to_a_draft_is_sent_again_as_one_for_a_draft() {
        let server = wiremock::MockServer::start().await;
        mount_draft_upload(
            &server,
            Some("draft"),
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "att-9", "title": "a.txt"}]
            })),
        )
        .await;
        let (_dir, path) = local_file("a.txt");

        let attachment = api_for(&server)
            .upload_attachment("12345", &path, None, Some("first"), true)
            .await
            .unwrap();

        assert_eq!(attachment.id, "att-9");
        assert_eq!(
            requests_of(&server).await,
            [
                NAME_CHECK,
                UPLOAD,
                STATUS_READ,
                &format!("{UPLOAD}?status=draft"),
            ]
        );
        // The file is read afresh, with everything the first send had.
        let uploads = uploads(&server).await;
        for sent in &uploads {
            for part in ["filename=\"a.txt\"", "new bytes", "first", "true"] {
                assert!(sent.contains(part), "{part} missing from {sent}");
            }
        }
    }

    /// Only a draft is sent the file again: any other 404 is reported as it
    /// came, whatever the read of the content says.
    #[tokio::test]
    async fn an_upload_answered_404_is_not_repeated_unless_the_content_is_a_draft() {
        for (status, reads) in [
            (Some("current"), &[STATUS_READ][..]),
            (Some("trashed"), &[STATUS_READ]),
            (None, &[STATUS_READ, BLOG_STATUS_READ, V1_READ]),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_draft_upload(&server, status, wiremock::ResponseTemplate::new(200)).await;
            let (_dir, path) = local_file("a.txt");

            let error = api_for(&server)
                .upload_attachment("12345", &path, None, None, false)
                .await
                .unwrap_err();

            assert!(is_not_found(&error), "{status:?}: {error:#}");
            assert!(
                error.to_string().contains(NO_CURRENT_CONTENT),
                "{status:?}: {error:#}"
            );
            assert_eq!(
                requests_of(&server).await,
                [&[NAME_CHECK, UPLOAD][..], reads].concat(),
                "{status:?}"
            );
        }
    }

    /// Without the status the draft is not known for one, so the reason is
    /// given with the upload's own answer.
    #[tokio::test]
    async fn an_upload_says_why_the_status_could_not_be_read() {
        let server = wiremock::MockServer::start().await;
        mount_draft_upload(&server, None, wiremock::ResponseTemplate::new(200)).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(
                "^/wiki/(api/v2/pages|rest/api/content)/12345$",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("no read"))
            .with_priority(1)
            .mount(&server)
            .await;
        let (_dir, path) = local_file("a.txt");

        let error = api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();

        assert!(is_not_found(&error), "{error:#}");
        let message = format!("{error:#}");
        for part in ["whether 12345 is a draft failed", "403", NO_CURRENT_CONTENT] {
            assert!(message.contains(part), "{part} missing from {message}");
        }
        assert_eq!(uploads(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn an_upload_a_draft_refuses_reports_that_answer() {
        let server = wiremock::MockServer::start().await;
        mount_draft_upload(
            &server,
            Some("draft"),
            wiremock::ResponseTemplate::new(403).set_body_string("no permission to attach"),
        )
        .await;
        let (_dir, path) = local_file("a.txt");

        let error = api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("403"), "{error}");
        assert!(error.contains("no permission to attach"), "{error}");
        assert_eq!(uploads(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn an_upload_that_fails_otherwise_reads_no_status() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let (_dir, path) = local_file("a.txt");

        api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();

        assert_eq!(requests_of(&server).await, [NAME_CHECK, UPLOAD]);
    }

    /// The bodies of the uploads the server received.
    async fn uploads(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    #[tokio::test]
    async fn update_attachment_refuses_a_trashed_attachment() {
        let server = wiremock::MockServer::start().await;
        let mut trashed = a_txt();
        trashed["status"] = serde_json::json!("trashed");
        trashed["version"] = serde_json::json!({"number": 1});
        // Cloud lists no trashed attachment, and would answer the upload with
        // success.
        mount_update(
            &server,
            trashed.clone(),
            serde_json::json!([]),
            serde_json::json!({"id": "att-1", "title": "a.txt", "version": {"number": 1}}),
        )
        .await;
        let (_dir, path) = local_file("a.txt");

        for filename in [None, Some("renamed.txt")] {
            let error = api_for(&server)
                .update_attachment("12345", "att-1", &path, filename, None, false)
                .await
                .unwrap_err()
                .to_string();

            assert!(error.contains("att-1 is in the trash"), "{error}");
            assert!(error.contains("Nothing was uploaded"), "{error}");
        }
        assert_eq!(
            requests_of(&server).await,
            ["GET /wiki/api/v2/attachments/att-1"; 2]
        );
    }

    #[tokio::test]
    async fn update_attachment_requires_the_version_to_go_up() {
        for (read, answered, succeeds) in [
            (Some(1), Some(1), false),
            (Some(3), Some(2), false),
            (Some(1), Some(2), true),
            // Nothing to compare where either side gives no version.
            (None, Some(1), true),
            (Some(1), None, true),
        ] {
            let server = wiremock::MockServer::start().await;
            let mut current = a_txt();
            current["status"] = serde_json::json!("current");
            if let Some(number) = read {
                current["version"] = serde_json::json!({"number": number});
            }
            let mut stored = serde_json::json!({"id": "att-1", "title": "a.txt"});
            if let Some(number) = answered {
                stored["version"] = serde_json::json!({"number": number});
            }
            mount_update(
                &server,
                current.clone(),
                serde_json::json!([current]),
                stored,
            )
            .await;
            let (_dir, path) = local_file("a.txt");

            let updated = api_for(&server)
                .update_attachment("12345", "att-1", &path, None, None, false)
                .await;

            if succeeds {
                assert_eq!(updated.unwrap().version, answered);
            } else {
                let error = updated.unwrap_err().to_string();
                assert!(
                    error.contains("did not give attachment att-1 a new version"),
                    "{error}"
                );
                assert!(
                    error.contains("check the attachments on page 12345"),
                    "{error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn update_attachment_keeps_the_existing_name() {
        let server = wiremock::MockServer::start().await;
        mount_update(
            &server,
            a_txt(),
            serde_json::json!([a_txt(), b_txt()]),
            serde_json::json!({"id": "att-1", "title": "a.txt"}),
        )
        .await;
        // The local file has the other attachment's name.
        let (_dir, path) = local_file("b.txt");

        api_for(&server)
            .update_attachment("12345", "att-1", &path, None, None, false)
            .await
            .unwrap();

        let uploads = uploads(&server).await;
        assert_eq!(uploads.len(), 1);
        assert!(
            uploads[0].contains("name=\"file\"; filename=\"a.txt\""),
            "{}",
            uploads[0]
        );
        assert!(!uploads[0].contains("b.txt"));
    }

    #[tokio::test]
    async fn update_attachment_keeps_the_comment_unless_one_is_given() {
        let mut existing = a_txt();
        existing["comment"] = serde_json::json!("the description");
        for (given, sent) in [
            (None, Some("the description")),
            (Some("replaced"), Some("replaced")),
            // An empty comment clears the description.
            (Some(""), Some("")),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_update(
                &server,
                existing.clone(),
                serde_json::json!([existing]),
                serde_json::json!({"id": "att-1", "title": "a.txt"}),
            )
            .await;
            let (_dir, path) = local_file("a.txt");

            api_for(&server)
                .update_attachment("12345", "att-1", &path, None, given, false)
                .await
                .unwrap();

            let body = &uploads(&server).await[0];
            let field = sent.map(|c| format!("name=\"comment\"\r\n\r\n{c}\r\n"));
            assert!(body.contains(&field.unwrap()), "{given:?}: {body}");
        }
    }

    #[tokio::test]
    async fn update_attachment_sends_no_comment_where_there_is_none() {
        let mut existing = a_txt();
        existing["comment"] = serde_json::json!("");
        let server = wiremock::MockServer::start().await;
        mount_update(
            &server,
            existing.clone(),
            serde_json::json!([existing]),
            serde_json::json!({"id": "att-1", "title": "a.txt"}),
        )
        .await;
        let (_dir, path) = local_file("a.txt");

        api_for(&server)
            .update_attachment("12345", "att-1", &path, None, None, false)
            .await
            .unwrap();

        assert!(!uploads(&server).await[0].contains("name=\"comment\""));
    }

    #[tokio::test]
    async fn update_attachment_renames_only_when_asked() {
        let server = wiremock::MockServer::start().await;
        mount_update(
            &server,
            a_txt(),
            serde_json::json!([a_txt(), b_txt()]),
            serde_json::json!({"id": "att-1", "title": "c.txt"}),
        )
        .await;
        let (_dir, path) = local_file("local.txt");

        api_for(&server)
            .update_attachment("12345", "att-1", &path, Some(" c.txt "), None, false)
            .await
            .unwrap();

        assert!(uploads(&server).await[0].contains("filename=\"c.txt\""));
    }

    #[tokio::test]
    async fn update_attachment_may_change_the_case_of_its_own_name() {
        let server = wiremock::MockServer::start().await;
        mount_update(
            &server,
            a_txt(),
            serde_json::json!([a_txt(), b_txt()]),
            serde_json::json!({"id": "att-1", "title": "A.txt"}),
        )
        .await;
        let (_dir, path) = local_file("local.txt");

        api_for(&server)
            .update_attachment("12345", "att-1", &path, Some("A.txt"), None, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_attachment_refuses_a_name_used_by_another() {
        for name in ["b.txt", "B.TXT", " b.txt"] {
            let server = wiremock::MockServer::start().await;
            mount_update(
                &server,
                a_txt(),
                serde_json::json!([a_txt(), b_txt()]),
                serde_json::json!({}),
            )
            .await;
            let (_dir, path) = local_file("local.txt");

            let err = api_for(&server)
                .update_attachment("12345", "att-1", &path, Some(name), None, false)
                .await
                .unwrap_err()
                .to_string();

            assert!(err.contains("att-2"), "{err}");
            assert!(err.contains("Nothing was uploaded"), "{err}");
            assert!(uploads(&server).await.is_empty());
        }
    }

    /// When two attachments already share a name, Confluence can write onto the
    /// other one whether the name is kept or changed.
    #[tokio::test]
    async fn update_attachment_refuses_while_its_name_is_shared() {
        for filename in [None, Some("unique.txt")] {
            let server = wiremock::MockServer::start().await;
            let twin = serde_json::json!({"id": "att-2", "title": "A.TXT", "pageId": "12345"});
            mount_update(
                &server,
                a_txt(),
                serde_json::json!([a_txt(), twin]),
                serde_json::json!({}),
            )
            .await;
            let (_dir, path) = local_file("local.txt");

            let err = api_for(&server)
                .update_attachment("12345", "att-1", &path, filename, None, false)
                .await
                .unwrap_err()
                .to_string();

            assert!(err.contains("att-2"), "{err}");
            assert!(err.contains("Delete or rename"), "{err}");
            assert!(uploads(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn update_attachment_checks_every_page_of_names() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::query_param("cursor", "next+page"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [b_txt()]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .and(wiremock::matchers::query_param("limit", "250"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [a_txt()],
                    "_links": {
                        "next": "/wiki/api/v2/pages/12345/attachments?cursor=next%2Bpage"
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(a_txt()))
            .mount(&server)
            .await;
        let (_dir, path) = local_file("local.txt");

        let err = api_for(&server)
            .update_attachment("12345", "att-1", &path, Some("b.txt"), None, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("att-2"), "{err}");
        assert!(uploads(&server).await.is_empty());
    }

    #[tokio::test]
    async fn update_attachment_refuses_the_wrong_page() {
        for (attachment, expected) in [
            (a_txt(), "belongs to 12345"),
            (
                serde_json::json!({"id": "att-1", "title": "a.txt"}),
                "Cannot confirm",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_update(
                &server,
                attachment,
                serde_json::json!([]),
                serde_json::json!({}),
            )
            .await;
            let (_dir, path) = local_file("local.txt");

            let err = api_for(&server)
                .update_attachment("999", "att-1", &path, None, None, false)
                .await
                .unwrap_err();

            assert!(err.to_string().contains(expected), "{err}");
            assert!(uploads(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn update_attachment_looks_up_names_on_a_blog_post() {
        let server = wiremock::MockServer::start().await;
        let on_blog = serde_json::json!({"id": "att-1", "title": "a.txt", "blogPostId": "777"});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&on_blog))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [on_blog]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/777/child/attachment/att-1/data",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "att-1", "title": "a.txt"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, path) = local_file("local.txt");

        api_for(&server)
            .update_attachment("777", "att-1", &path, None, None, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_attachment_rejects_a_response_for_something_else() {
        for (stored, expected) in [
            (
                serde_json::json!({"id": "att-2", "title": "a.txt"}),
                "to attachment att-2 instead of att-1",
            ),
            (
                serde_json::json!({"id": "att-1", "title": "a"}),
                "stored attachment att-1 as \"a\", not \"a.txt\"",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_update(&server, a_txt(), serde_json::json!([a_txt()]), stored).await;
            let (_dir, path) = local_file("local.txt");

            let err = api_for(&server)
                .update_attachment("12345", "att-1", &path, None, None, false)
                .await
                .unwrap_err();

            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[tokio::test]
    async fn attachment_names_with_quotes_are_sent_as_filename_star() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-1", "title": "say \"hi\"; é.txt"}]
                })),
            )
            .mount(&server)
            .await;
        let (_dir, path) = local_file("local.txt");

        api_for(&server)
            .upload_attachment("12345", &path, Some("say \"hi\"; é.txt"), Some("c"), true)
            .await
            .unwrap();

        let body = &uploads(&server).await[0];
        assert!(
            body.contains(
                "Content-Disposition: form-data; name=\"file\"; \
                 filename*=utf-8''say%20%22hi%22%3B%20%C3%A9.txt; x=\"\"\r\n\
                 Content-Type: text/plain\r\n\r\nnew bytes\r\n"
            ),
            "{body}"
        );
        // The other fields are unaffected.
        assert!(body.contains("name=\"comment\"\r\n\r\nc\r\n"), "{body}");
        assert!(
            body.contains("name=\"minorEdit\"\r\n\r\ntrue\r\n"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn attachment_names_confluence_would_change_are_rejected() {
        let server = wiremock::MockServer::start().await;
        let (_dir, path) = local_file("local.txt");
        let api = api_for(&server);

        for name in ["", "  ", "a/b.txt", "a\\b.txt", "a\nb.txt", "a\u{7f}b"] {
            for err in [
                api.upload_attachment("12345", &path, Some(name), None, false)
                    .await
                    .unwrap_err(),
                api.update_attachment("12345", "att-1", &path, Some(name), None, false)
                    .await
                    .unwrap_err(),
            ] {
                assert!(
                    err.to_string().starts_with("Invalid attachment filename"),
                    "{name:?}: {err}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_reports_a_different_stored_name() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-9", "title": "Report.txt"}]
                })),
            )
            .mount(&server)
            .await;
        let (_dir, path) = local_file("report.txt");

        let err = api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("att-9"), "{err}");
    }

    #[tokio::test]
    async fn upload_attachment_refuses_a_directory_without_a_request() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let error = ConfluenceApi::new(client)
            .upload_attachment("12345", dir.path(), Some("x.txt"), None, false)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Cannot upload {}: it is a directory", dir.path().display())
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_page_not_found() {
        // Every listing answers 404, as for an ID Confluence does not know.
        let server = wiremock::MockServer::start().await;
        let (_dir, path) = local_file("x.bin");

        let err = api_for(&server)
            .upload_attachment("99999", &path, None, None, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("404"), "{err}");
        assert_eq!(
            requests(&server).await,
            [
                "GET /wiki/api/v2/pages/99999/attachments?limit=250",
                "GET /wiki/api/v2/blogposts/99999/attachments?limit=250",
                "GET /wiki/api/v2/custom-content/99999/attachments?limit=250",
            ]
        );
    }

    /// The method, path and query of each request the server received.
    async fn requests(server: &wiremock::MockServer) -> Vec<String> {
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

    #[tokio::test]
    async fn upload_attachment_refuses_a_name_the_page_already_has() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(
            &server,
            "12345",
            serde_json::json!([a_txt(), {"id": "att-3", "title": "\u{e9}-\u{fc}.txt"}]),
        )
        .await;
        let (_dir, path) = local_file("local.txt");

        // The same name, and names that differ from it only in case.
        for (name, existing) in [
            ("a.txt", "att-1"),
            ("A.TXT", "att-1"),
            (" a.TXT ", "att-1"),
            ("\u{c9}-\u{dc}.TXT", "att-3"),
        ] {
            let err = api_for(&server)
                .upload_attachment("12345", &path, Some(name), None, false)
                .await
                .unwrap_err()
                .to_string();

            assert!(err.contains(&format!("Attachment {existing} ")), "{err}");
            assert!(
                err.contains(&format!("update attachment {existing}")),
                "{err}"
            );
            assert!(err.ends_with("Nothing was uploaded."), "{err}");
        }
        assert!(uploads(&server).await.is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_checks_the_local_files_own_name() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([a_txt()]))
            .await;
        let (_dir, path) = local_file("A.txt");

        let err = api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("att-1"), "{err}");
        assert!(uploads(&server).await.is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_checks_every_page_of_names() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::query_param("cursor", "two"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [b_txt()]})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [a_txt()],
                    "_links": {
                        "next": "/wiki/api/v2/pages/12345/attachments?limit=250&cursor=two"
                    }
                })),
            )
            .mount(&server)
            .await;
        let (_dir, path) = local_file("B.txt");

        let err = api_for(&server)
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("att-2"), "{err}");
        assert!(uploads(&server).await.is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_checks_the_names_on_a_blog_post() {
        // The pages listing answers 404 for a blog post's ID.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [a_txt()]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/777/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-5", "title": "c.txt"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, path) = local_file("c.txt");
        let api = api_for(&server);

        let err = api
            .upload_attachment("777", &path, Some("A.txt"), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("att-1"), "{err}");
        assert!(uploads(&server).await.is_empty());

        let uploaded = api
            .upload_attachment("777", &path, None, None, false)
            .await
            .unwrap();
        assert_eq!(uploaded.id, "att-5");
    }

    #[tokio::test]
    async fn upload_attachment_sends_nothing_when_the_names_cannot_be_listed() {
        for status in [403, 500] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .respond_with(wiremock::ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let (_dir, path) = local_file("c.txt");

            let err = api_for(&server)
                .upload_attachment("12345", &path, None, None, false)
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains(&status.to_string()), "{err:#}");
            assert!(uploads(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn upload_attachment_too_large() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(413).set_body_string("Request entity too large"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        tokio::fs::write(&path, b"x").await.unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("413"));
        assert!(msg.contains("Request entity too large"));
    }

    #[tokio::test]
    async fn upload_attachment_overrides_filename() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "a", "title": "renamed.png"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.bin");
        tokio::fs::write(&path, b"data").await.unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = api
            .upload_attachment("12345", &path, Some("renamed.png"), None, true)
            .await
            .unwrap();
        assert_eq!(attachment.title, "renamed.png");
    }

    // Regression for #1005: the v2 attachments path has no POST handler and
    // returns HTTP 405. Mount it returning 405 *and* the correct v1 path
    // returning success; the upload must succeed, proving it targets v1.
    #[tokio::test]
    async fn upload_attachment_uses_v1_endpoint_not_v2() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(405)
                    .set_body_string(r#"{"errors":[{"status":405,"code":"METHOD_NOT_ALLOWED"}]}"#),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-9", "title": "ok.png"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ok.png");
        tokio::fs::write(&path, b"data").await.unwrap();

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = api
            .upload_attachment("12345", &path, None, None, false)
            .await
            .unwrap();
        assert_eq!(attachment.id, "att-9");
    }

    #[tokio::test]
    async fn list_attachments_success() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .and(wiremock::matchers::query_param("limit", "25"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "a1", "title": "one.png", "mediaType": "image/png", "fileSize": 100, "version": {"number": 1}},
                        {"id": "a2", "title": "two.pdf", "mediaType": "application/pdf"}
                    ],
                    "_links": {"next": "/wiki/api/v2/pages/12345/attachments?cursor=NEXT&limit=25"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api.list_attachments("12345", None, 25).await.unwrap();
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].id, "a1");
        assert_eq!(page.results[0].file_size, Some(100));
        assert_eq!(page.next_cursor.as_deref(), Some("NEXT"));
    }

    #[tokio::test]
    async fn list_attachments_no_more_pages() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": []
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api.list_attachments("12345", None, 25).await.unwrap();
        assert!(page.results.is_empty());
        assert!(page.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_attachments_page_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99999/attachments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.list_attachments("99999", None, 25).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn add_labels_sends_at_most_20_per_request() {
        // Issue #88: 21 or more labels failed with `labels.too.many.entries`.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let labels: Vec<String> = (1..=25).map(|n| format!("l{n}")).collect();
        let added = api.add_labels("12345", &labels).await.unwrap();
        assert_eq!(added, labels);

        let sizes: Vec<usize> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.body_json::<Vec<serde_json::Value>>().unwrap().len())
            .collect();
        assert_eq!(sizes, [20, 5]);
    }

    #[tokio::test]
    async fn add_labels_checks_every_batch_before_sending_the_first() {
        // Issue #222: a bad label in a later batch left the earlier ones added.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        for bad in ["x".repeat(256), "nul\0".to_string()] {
            let mut labels: Vec<String> = (1..=24).map(|n| format!("l{n}")).collect();
            labels.push(bad);
            let error = api.add_labels("12345", &labels).await.unwrap_err();
            assert!(error.to_string().ends_with("Nothing was added."), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_attachments_of_a_blog_post() {
        // Issue #88: only the pages collection was asked, which answers 404
        // for a blog post.
        let server = wiremock::MockServer::start().await;
        for limit in ["25", "250"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/wiki/api/v2/blogposts/777/attachments",
                ))
                .and(wiremock::matchers::query_param("limit", limit))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"results": [
                        {"id": "att1", "title": "a.png", "mediaType": "image/png", "fileSize": 1}
                    ]}),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for limit in [25, 0] {
            let listed = api.list_attachments("777", None, limit).await.unwrap();
            assert_eq!(listed.results[0].id, "att1");
        }
        let asked: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(asked[0], "/wiki/api/v2/pages/777/attachments");
        assert_eq!(asked[1], "/wiki/api/v2/blogposts/777/attachments");
    }

    #[tokio::test]
    async fn list_attachments_pagination_round_trip() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .and(wiremock::matchers::query_param("cursor", "PAGE2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "a3", "title": "three.bin"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let page = api
            .list_attachments("12345", Some("PAGE2"), 25)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.results[0].id, "a3");
    }

    /// Answers the read of attachment `att-1`, in `status`.
    async fn mount_attachment_in(server: &wiremock::MockServer, status: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "a.png", "status": status, "pageId": "12345"
                })),
            )
            .mount(server)
            .await;
    }

    /// The method, path and query of each request `server` received.
    async fn requests_of(server: &wiremock::MockServer) -> Vec<String> {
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

    #[tokio::test]
    async fn delete_attachment_success() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "current").await;

        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        assert!(api.delete_attachment("att-1", false).await.is_ok());
        assert_eq!(
            requests_of(&server).await,
            [
                "GET /wiki/api/v2/attachments/att-1",
                "DELETE /wiki/api/v2/attachments/att-1"
            ]
        );
    }

    /// rust-works/jiraiya#494: Confluence answers a delete of a trashed
    /// attachment with success and changes nothing, so it is refused.
    #[tokio::test]
    async fn delete_attachment_refuses_one_already_in_the_trash() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_attachment("att-1", false).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Attachment att-1 is already in the trash; pass --purge (MCP: `purge`) to delete it \
             permanently"
        );
        assert_eq!(
            requests_of(&server).await,
            ["GET /wiki/api/v2/attachments/att-1"]
        );
    }

    /// rust-works/jiraiya#560: Cloud answers a purge of a current attachment
    /// with a 404, so it is trashed first. One in the trash is only purged.
    #[tokio::test]
    async fn delete_attachment_with_purge_trashes_what_is_not_in_the_trash() {
        for (status, sent) in [
            (
                "current",
                [
                    "GET /wiki/api/v2/attachments/att-1",
                    "DELETE /wiki/api/v2/attachments/att-1",
                    "DELETE /wiki/api/v2/attachments/att-1?purge=true",
                ]
                .as_slice(),
            ),
            (
                "trashed",
                [
                    "GET /wiki/api/v2/attachments/att-1",
                    "DELETE /wiki/api/v2/attachments/att-1?purge=true",
                ]
                .as_slice(),
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_attachment_in(&server, status).await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .mount(&server)
                .await;

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let api = ConfluenceApi::new(client);
            api.delete_attachment("att-1", true).await.unwrap();
            assert_eq!(requests_of(&server).await, sent, "{status}");
        }
    }

    /// A purge refused after the move says the attachment is in the trash.
    #[tokio::test]
    async fn a_failed_purge_after_the_trash_says_the_attachment_is_in_the_trash() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::query_param_is_missing("purge"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::query_param("purge", "true"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("no"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_attachment("att-1", true).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Attachment att-1 was moved to the trash but not purged"
        );
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    /// rust-works/jiraiya#625: cancelled during the move to the trash, a
    /// purge of an attachment is not sent; cancelled before it, nothing is.
    #[tokio::test]
    async fn a_cancelled_purge_of_a_current_attachment_stops_before_the_next_request() {
        use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};
        use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};

        let server = wiremock::MockServer::start().await;
        let token = tokio_util::sync::CancellationToken::new();
        mount_attachment_in(&server, "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: wiremock::ResponseTemplate::new(204),
            })
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        for (token, expected) in [
            (
                token,
                "The request was cancelled, so jiraiya sent no further request: Attachment \
                 att-1 was moved to the trash and not purged",
            ),
            (cancelled(), NOTHING_SUBMITTED),
        ] {
            let error = interrupt::scope(token, api.delete_attachment("att-1", true))
                .await
                .unwrap_err();
            assert_eq!(error.downcast::<Cancelled>().unwrap().0, expected);
        }
        assert_eq!(
            crate::test_support::writes_sent(&server).await,
            ["DELETE /wiki/api/v2/attachments/att-1"]
        );
    }

    /// rust-works/jiraiya#661: the purge of an attachment already in the
    /// trash is one request, but a cancelled one is not sent.
    #[tokio::test]
    async fn a_cancelled_purge_of_a_trashed_attachment_is_not_sent() {
        use crate::atlassian::interrupt::{self, test_support::cancelled, Cancelled};

        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed").await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let error = interrupt::scope(cancelled(), api.delete_attachment("att-1", true))
            .await
            .unwrap_err();

        assert_eq!(
            error.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled before anything was submitted: Attachment att-1 was not \
             purged and is still in the trash"
        );
        assert_eq!(
            requests_of(&server).await,
            ["GET /wiki/api/v2/attachments/att-1"]
        );
    }

    #[tokio::test]
    async fn delete_attachment_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/missing"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_attachment("missing", false).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Attachment missing does not exist, or you cannot see it, so nothing was deleted"
        );
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A read that fails other than with a 404 stops the delete too.
    #[tokio::test]
    async fn delete_attachment_stops_when_it_cannot_be_read() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.delete_attachment("att-1", false).await.unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A refused `DELETE` is reported, with a purge or without.
    #[tokio::test]
    async fn delete_attachment_reports_a_refused_delete() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(2)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        for purge in [false, true] {
            let err = api.delete_attachment("att-1", purge).await.unwrap_err();
            assert!(err.to_string().contains("403"), "{err}");
        }
    }

    #[test]
    fn an_attachment_delete_is_planned_from_its_status() {
        for (status, purge, removal) in [
            (Some("current"), false, ContentRemoval::Trash),
            (Some("current"), true, ContentRemoval::TrashThenPurge),
            (Some("trashed"), true, ContentRemoval::Purge),
            (None, false, ContentRemoval::Trash),
            (None, true, ContentRemoval::TrashThenPurge),
        ] {
            assert_eq!(
                ContentRemoval::plan_attachment("att-1", status, purge).unwrap(),
                removal,
                "{status:?} {purge}"
            );
        }
        let err = ContentRemoval::plan_attachment("att-1", Some("trashed"), false).unwrap_err();
        assert!(err.to_string().contains("already in the trash"), "{err}");
    }

    // ── resolve_attachment_download_url ────────────────────────────────

    #[test]
    fn resolve_download_url_root_relative_gets_wiki_prefix() {
        assert_eq!(
            resolve_attachment_download_url(
                "https://org.atlassian.net",
                "/download/attachments/123/foo.png?version=1"
            ),
            "https://org.atlassian.net/wiki/download/attachments/123/foo.png?version=1"
        );
    }

    #[test]
    fn resolve_download_url_already_has_wiki_prefix() {
        assert_eq!(
            resolve_attachment_download_url(
                "https://org.atlassian.net/",
                "/wiki/download/attachments/123/foo.png"
            ),
            "https://org.atlassian.net/wiki/download/attachments/123/foo.png"
        );
    }

    #[test]
    fn resolve_download_url_absolute_passes_through() {
        let abs = "https://api.media.atlassian.com/file/abc/binary?token=xyz";
        assert_eq!(
            resolve_attachment_download_url("https://org.atlassian.net", abs),
            abs
        );
    }

    #[test]
    fn resolve_download_url_bare_relative_gets_wiki_prefix() {
        assert_eq!(
            resolve_attachment_download_url("https://org.atlassian.net", "download/x"),
            "https://org.atlassian.net/wiki/download/x"
        );
    }

    // ── get_attachment / download_attachment ───────────────────────────

    #[tokio::test]
    async fn get_attachment_maps_v2_fields() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "mediaType": "image/png",
                    "fileSize": 2048,
                    "downloadLink": "/download/attachments/12345/diagram.png?version=2",
                    "version": {"number": 2},
                    "pageId": "12345",
                    "fileId": "file-1"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = api.get_attachment("att-1").await.unwrap();

        assert_eq!(attachment.id, "att-1");
        assert_eq!(attachment.title, "diagram.png");
        assert_eq!(attachment.media_type.as_deref(), Some("image/png"));
        assert_eq!(attachment.file_size, Some(2048));
        assert_eq!(
            attachment.download_url.as_deref(),
            Some("/download/attachments/12345/diagram.png?version=2")
        );
        assert_eq!(attachment.version, Some(2));
        assert_eq!(attachment.page_id.as_deref(), Some("12345"));
        assert_eq!(attachment.file_id.as_deref(), Some("file-1"));
    }

    #[tokio::test]
    async fn get_attachment_not_found() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/missing"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_attachment("missing").await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn download_attachment_fetches_metadata_then_bytes() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "notes.txt",
                    "mediaType": "text/plain",
                    "fileSize": 5,
                    "downloadLink": "/download/attachments/12345/notes.txt"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/notes.txt",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let (attachment, bytes) = api.download_attachment("att-1").await.unwrap();

        assert_eq!(attachment.title, "notes.txt");
        assert_eq!(bytes, b"hello");
    }

    // ── downloads from a draft (rust-works/jiraiya#649) ───────────

    /// Mounts an attachment of content 12345, whose reads, as a page in v2 and
    /// in v1, are answered `status`. Its link is answered 404 unless it says
    /// `status=draft`.
    async fn mount_draft_download(
        server: &wiremock::MockServer,
        status: wiremock::ResponseTemplate,
    ) {
        use wiremock::matchers::{method, path, query_param};
        for content in ["/wiki/api/v2/pages/12345", "/wiki/rest/api/content/12345"] {
            wiremock::Mock::given(method("GET"))
                .and(path(content))
                .respond_with(status.clone())
                .mount(server)
                .await;
        }
        wiremock::Mock::given(method("GET"))
            .and(path(DRAFT_LINK_PATH))
            .and(query_param("status", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .with_priority(1)
            .mount(server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path(DRAFT_LINK_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string(NO_CURRENT_CONTENT))
            .mount(server)
            .await;
    }

    const DRAFT_LINK: &str = "/rest/api/content/12345/child/attachment/att-1/download";
    const DRAFT_LINK_PATH: &str = "/wiki/rest/api/content/12345/child/attachment/att-1/download";

    /// A v2 read of content in `status`.
    fn content_reading(status: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "12345", "status": status, "spaceId": "98"
        }))
    }

    fn linked_attachment(link: &str, page_id: Option<&str>) -> ConfluenceAttachment {
        ConfluenceAttachment {
            id: "att-1".to_string(),
            title: "a.txt".to_string(),
            media_type: None,
            file_size: None,
            download_url: Some(link.to_string()),
            version: None,
            page_id: page_id.map(str::to_string),
            file_id: None,
        }
    }

    #[tokio::test]
    async fn a_download_from_a_draft_is_asked_for_again_as_one_from_a_draft() {
        for (link, query) in [
            (DRAFT_LINK.to_string(), ""),
            (
                format!("{DRAFT_LINK}?version=1&api=v2"),
                "version=1&api=v2&",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_draft_download(&server, content_reading("draft")).await;

            let bytes = api_for(&server)
                .download_attachment_bytes(&linked_attachment(&link, Some("12345")))
                .await
                .unwrap();

            assert_eq!(bytes, b"hello");
            let asked = if query.is_empty() {
                String::new()
            } else {
                format!("?{}", query.trim_end_matches('&'))
            };
            assert_eq!(
                requests_of(&server).await,
                [
                    format!("GET {DRAFT_LINK_PATH}{asked}"),
                    STATUS_READ.to_string(),
                    format!("GET {DRAFT_LINK_PATH}?{query}status=draft"),
                ]
            );
        }
    }

    /// A blog post's attachment is listed without its owner, which its own
    /// record names.
    #[tokio::test]
    async fn a_download_from_a_draft_blog_post_reads_the_owner_first() {
        let server = wiremock::MockServer::start().await;
        mount_draft_download(&server, wiremock::ResponseTemplate::new(404)).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/12345"))
            .respond_with(content_reading("draft"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "a.txt", "blogPostId": "12345"
                })),
            )
            .mount(&server)
            .await;

        let bytes = api_for(&server)
            .download_attachment_bytes(&linked_attachment(DRAFT_LINK, None))
            .await
            .unwrap();

        assert_eq!(bytes, b"hello");
        assert_eq!(
            requests_of(&server).await,
            [
                format!("GET {DRAFT_LINK_PATH}"),
                "GET /wiki/api/v2/attachments/att-1".to_string(),
                STATUS_READ.to_string(),
                BLOG_STATUS_READ.to_string(),
                format!("GET {DRAFT_LINK_PATH}?status=draft"),
            ]
        );
    }

    /// Only a draft is asked again: any other 404 is reported as it came,
    /// whatever is read about the content.
    #[tokio::test]
    async fn a_download_answered_404_is_not_repeated_unless_the_content_is_a_draft() {
        for (status, reads) in [
            (content_reading("current"), &[STATUS_READ][..]),
            (content_reading("trashed"), &[STATUS_READ]),
            (
                wiremock::ResponseTemplate::new(404),
                &[STATUS_READ, BLOG_STATUS_READ, V1_READ],
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_draft_download(&server, status).await;

            let error = api_for(&server)
                .download_attachment_bytes(&linked_attachment(DRAFT_LINK, Some("12345")))
                .await
                .unwrap_err();

            assert!(is_not_found(&error), "{error:#}");
            assert!(error.to_string().contains(NO_CURRENT_CONTENT), "{error:#}");
            assert_eq!(
                requests_of(&server).await,
                [&[format!("GET {DRAFT_LINK_PATH}").as_str()][..], reads].concat()
            );
        }

        // An attachment whose record is gone, or names no owner, has no
        // status to read.
        for record in [
            wiremock::ResponseTemplate::new(404),
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": "att-1", "title": "a.txt"})),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_draft_download(&server, content_reading("draft")).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
                .respond_with(record)
                .mount(&server)
                .await;

            let error = api_for(&server)
                .download_attachment_bytes(&linked_attachment(DRAFT_LINK, None))
                .await
                .unwrap_err();

            assert!(error.to_string().contains(NO_CURRENT_CONTENT), "{error:#}");
            assert_eq!(requests_of(&server).await.len(), 2);
        }
    }

    /// Without the status the draft is not known for one, so the reason is
    /// given with the download's own answer.
    #[tokio::test]
    async fn a_download_says_why_the_status_could_not_be_read() {
        let server = wiremock::MockServer::start().await;
        mount_draft_download(
            &server,
            wiremock::ResponseTemplate::new(403).set_body_string("no read"),
        )
        .await;

        let error = api_for(&server)
            .download_attachment_bytes(&linked_attachment(DRAFT_LINK, Some("12345")))
            .await
            .unwrap_err();

        let shown = format!("{error:#}");
        for part in [
            "no read",
            NO_CURRENT_CONTENT,
            "was not asked for as a draft's",
        ] {
            assert!(shown.contains(part), "{part} missing from {shown}");
        }
        // A v2 read that is refused leaves the answer to v1.
        assert_eq!(
            requests_of(&server).await,
            [&format!("GET {DRAFT_LINK_PATH}"), STATUS_READ, V1_READ]
        );
    }

    #[tokio::test]
    async fn a_download_from_server_dc_is_asked_for_once() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);

        let error = api
            .download_attachment_bytes(&linked_attachment("/download/a.txt", Some("12345")))
            .await
            .unwrap_err();

        assert!(is_not_found(&error), "{error:#}");
        assert_eq!(requests_of(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn download_attachment_bytes_missing_url_errors() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let attachment = ConfluenceAttachment {
            id: "att-1".to_string(),
            title: "x.txt".to_string(),
            media_type: None,
            file_size: None,
            download_url: None,
            version: None,
            page_id: None,
            file_id: None,
        };
        let err = api
            .download_attachment_bytes(&attachment)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no download URL"));
    }

    #[test]
    fn confluence_attachment_serialize_skips_none_fields() {
        let attachment = ConfluenceAttachment {
            id: "att-1".to_string(),
            title: "x.txt".to_string(),
            media_type: None,
            file_size: None,
            download_url: None,
            version: None,
            page_id: None,
            file_id: None,
        };
        let json = serde_json::to_value(&attachment).unwrap();
        assert_eq!(json["id"], "att-1");
        assert_eq!(json["title"], "x.txt");
        // Optional fields should be entirely absent (skip_serializing_if).
        assert!(json.get("media_type").is_none());
        assert!(json.get("file_size").is_none());
        assert!(json.get("download_url").is_none());
        assert!(json.get("version").is_none());
        assert!(json.get("page_id").is_none());
        assert!(json.get("file_id").is_none());
    }

    #[test]
    fn confluence_attachment_serialize_includes_some_fields() {
        let attachment = ConfluenceAttachment {
            id: "att-1".to_string(),
            title: "x.txt".to_string(),
            media_type: Some("text/plain".to_string()),
            file_size: Some(42),
            download_url: Some("/dl".to_string()),
            version: Some(3),
            page_id: Some("12345".to_string()),
            file_id: Some("f-1".to_string()),
        };
        let json = serde_json::to_value(&attachment).unwrap();
        assert_eq!(json["media_type"], "text/plain");
        assert_eq!(json["file_size"], 42);
        assert_eq!(json["version"], 3);
    }

    #[test]
    fn confluence_attachment_page_serialize_skips_none_cursor() {
        let page = ConfluenceAttachmentPage {
            results: vec![],
            next_cursor: None,
        };
        let json = serde_json::to_value(&page).unwrap();
        assert!(json.get("next_cursor").is_none());
    }

    // ── get_page_at_version ───────────────────────────────────────

    async fn mount_page_version(
        server: &wiremock::MockServer,
        page_id: &str,
        version: u32,
        adf_value: &str,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}"
            )))
            .and(wiremock::matchers::query_param(
                "version",
                version.to_string(),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": page_id,
                    "title": format!("Page {page_id} v{version}"),
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": version},
                    "body": {
                        "atlas_doc_format": {"value": adf_value}
                    }
                })),
            )
            .mount(server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_page_at_version_success() {
        use crate::atlassian::api::ContentMetadata;

        let server = wiremock::MockServer::start().await;
        mount_page_version(
            &server,
            "12",
            3,
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"v3"}]}]}"#,
        )
        .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let item = api.get_page_at_version("12", 3).await.unwrap();
        assert_eq!(item.id, "12");
        assert_eq!(item.title, "Page 12 v3");
        assert!(item.body_adf.is_some());
        match item.metadata {
            ContentMetadata::Confluence {
                space_key, version, ..
            } => {
                assert_eq!(space_key, "ENG");
                assert_eq!(version, Some(3));
            }
            ContentMetadata::Jira { .. } => panic!("expected Confluence metadata"),
        }
    }

    #[tokio::test]
    async fn get_page_at_version_404() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
            .and(wiremock::matchers::query_param("version", "99"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = api.get_page_at_version("12", 99).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn get_page_at_version_no_body() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12",
                    "title": "Empty",
                    "status": "current",
                    "spaceId": "1",
                    "version": {"number": 1}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "S"})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let item = api.get_page_at_version("12", 1).await.unwrap();
        assert!(item.body_adf.is_none());
    }

    // ── resolve_version ───────────────────────────────────────────

    const PAGE: ConfluenceContentType = ConfluenceContentType::Page;

    fn version_at(number: u32, created: &str) -> PageVersion {
        PageVersion {
            number,
            created_at: created.to_string(),
            author_id: String::new(),
            message: String::new(),
            minor_edit: false,
        }
    }

    fn fixture_versions() -> Vec<PageVersion> {
        // Newest-first.
        vec![
            version_at(5, "2026-05-09T10:00:00Z"),
            version_at(4, "2026-05-08T10:00:00Z"),
            version_at(3, "2026-05-07T10:00:00Z"),
            version_at(2, "2026-05-06T10:00:00Z"),
            version_at(1, "2026-05-05T10:00:00Z"),
        ]
    }

    #[test]
    fn resolve_version_latest() {
        let v = fixture_versions();
        assert_eq!(resolve_version("latest", &v, 5, PAGE).unwrap(), 5);
        assert_eq!(resolve_version("LATEST", &v, 5, PAGE).unwrap(), 5);
    }

    #[test]
    fn resolve_version_previous_relative_to_anchor() {
        let v = fixture_versions();
        // `previous` is relative to `relative_to`, not to head.
        assert_eq!(resolve_version("previous", &v, 5, PAGE).unwrap(), 4);
        assert_eq!(resolve_version("previous", &v, 3, PAGE).unwrap(), 2);
    }

    #[test]
    fn resolve_version_previous_at_first_version_errors() {
        let v = fixture_versions();
        let err = resolve_version("previous", &v, 1, PAGE).unwrap_err();
        assert!(err.to_string().contains("out of range"));
    }

    #[test]
    fn resolve_version_v_minus_offset() {
        let v = fixture_versions();
        assert_eq!(resolve_version("v-2", &v, 5, PAGE).unwrap(), 3);
        assert_eq!(resolve_version("V-1", &v, 5, PAGE).unwrap(), 4);
    }

    #[test]
    fn resolve_version_v_minus_zero_rejected() {
        let v = fixture_versions();
        let err = resolve_version("v-0", &v, 5, PAGE).unwrap_err();
        assert!(err.to_string().contains("> 0"));
    }

    #[test]
    fn resolve_version_v_minus_too_deep() {
        let v = fixture_versions();
        let err = resolve_version("v-10", &v, 5, PAGE).unwrap_err();
        assert!(err.to_string().contains("out of range"));
    }

    #[test]
    fn resolve_version_numeric_in_range() {
        let v = fixture_versions();
        assert_eq!(resolve_version("3", &v, 5, PAGE).unwrap(), 3);
    }

    #[test]
    fn resolve_version_numeric_not_present_names_the_content_type() {
        let v = fixture_versions();
        for (content_type, history) in [
            (PAGE, "page history"),
            (ConfluenceContentType::BlogPost, "blog post history"),
        ] {
            let err = resolve_version("99", &v, 5, content_type).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Version 99 not found in {history}")
            );
        }
    }

    #[test]
    fn resolve_version_iso_picks_latest_at_or_before() {
        let v = fixture_versions();
        // 2026-05-08T11:00:00Z is after v4 (10:00) but before v5 (next day),
        // so the latest version at-or-before is v4.
        assert_eq!(
            resolve_version("2026-05-08T11:00:00Z", &v, 5, PAGE).unwrap(),
            4
        );
        assert_eq!(
            resolve_version("2026-05-09T10:00:00Z", &v, 5, PAGE).unwrap(),
            5
        );
        // A date alone is its midnight, before that day's version.
        assert_eq!(resolve_version("2026-05-06", &v, 5, PAGE).unwrap(), 1);
    }

    #[test]
    fn resolve_version_compares_instants_not_strings() {
        let v = vec![
            version_at(2, "2026-05-08T10:00:00.500Z"),
            version_at(1, "2026-05-07T10:00:00.500Z"),
        ];
        // 20:00 at +11:00 is 09:00 UTC, an hour before version 2.
        for (reference, expected) in [
            ("2026-05-08T20:00:00+11:00", 1),
            ("2026-05-08T22:00:00+11:00", 2),
            ("2026-05-08T06:00:00-05:00", 2),
            ("2026-05-08T10:00:00Z", 1),
            ("2026-05-08T10:00:01Z", 2),
            ("2026-05-08T10:00:00.500Z", 2),
        ] {
            assert_eq!(
                resolve_version(reference, &v, 2, PAGE).unwrap(),
                expected,
                "{reference}"
            );
        }
        let err = resolve_version("2026-05-99", &v, 2, PAGE).unwrap_err();
        assert!(err.to_string().contains("ISO 8601"), "{err}");
    }

    #[test]
    fn resolve_version_iso_no_match_errors() {
        let v = fixture_versions();
        let err = resolve_version("2020-01-01", &v, 5, PAGE).unwrap_err();
        assert!(err.to_string().contains("at or before"));
    }

    #[test]
    fn resolve_version_empty_versions_names_the_content_type() {
        for (content_type, expected) in [
            (PAGE, "Page has no versions"),
            (ConfluenceContentType::BlogPost, "Blog post has no versions"),
        ] {
            let err = resolve_version("latest", &[], 0, content_type).unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn resolve_version_empty_string_rejected() {
        let v = fixture_versions();
        let err = resolve_version("   ", &v, 5, PAGE).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn resolve_version_unparseable() {
        let v = fixture_versions();
        let err = resolve_version("garbage", &v, 5, PAGE).unwrap_err();
        assert!(err.to_string().contains("Could not parse"));
    }

    #[test]
    fn resolve_version_v_minus_with_non_numeric_suffix_rejected() {
        // Exercises the `with_context` error path when v-N's suffix fails
        // to parse as a u32.
        let v = fixture_versions();
        let err = resolve_version("v-abc", &v, 5, PAGE).unwrap_err();
        assert!(
            err.to_string().contains("Invalid relative version offset"),
            "got: {err}"
        );
    }

    #[test]
    fn resolve_version_v_minus_resolves_to_missing_version_errors() {
        // Anchor (4) > offset (2), so the offset doesn't go negative — but
        // version 2 isn't in the truncated history. Exercises the
        // "Version N not found" path inside `offset_from`.
        let versions = vec![
            version_at(5, "2026-05-09T10:00:00Z"),
            version_at(4, "2026-05-08T10:00:00Z"),
            // v3 and v2 are absent (e.g., the cap dropped them).
        ];
        for (content_type, history) in [
            (PAGE, "page history"),
            (ConfluenceContentType::BlogPost, "blog post history"),
        ] {
            let err = resolve_version("v-2", &versions, 4, content_type).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Version 2 not found in {history} (resolved from anchor 4 - 2)")
            );
        }
    }

    #[tokio::test]
    async fn get_page_at_version_with_body_but_no_atlas_doc_format() {
        // Exercises the `else { None }` arm where body is present but
        // `atlas_doc_format` is missing.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12",
                    "title": "T",
                    "status": "current",
                    "spaceId": "1",
                    "version": {"number": 1},
                    "body": { /* atlas_doc_format absent */ }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "S"})),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let item = api.get_page_at_version("12", 1).await.unwrap();
        assert!(item.body_adf.is_none());
    }

    // ── publish, restore and discard (issue rust-works/jiraiya#91) ──

    mod page_lifecycle {
        use super::*;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// An ADF document holding one paragraph of `text`, as Confluence
        /// returns it: a JSON string.
        fn adf(text: &str) -> String {
            serde_json::json!({
                "version": 1, "type": "doc",
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
            })
            .to_string()
        }

        /// Page 12345 as the v2 API returns it.
        fn page(status: &str, version: u32, title: &str, body: Option<&str>) -> serde_json::Value {
            let mut page = serde_json::json!({
                "id": "12345", "title": title, "status": status, "spaceId": "98765",
                "version": {"number": version}
            });
            if let Some(body) = body {
                page["body"] = serde_json::json!({"atlas_doc_format": {"value": body}});
            }
            page
        }

        /// A server whose read of page 12345 returns `page`.
        async fn server_with(page: serde_json::Value) -> (MockServer, ConfluenceApi) {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page))
                .mount(&server)
                .await;
            // No other page holds the title.
            crate::test_support::mount_space_title_holders(&server, "98765", serde_json::json!([]))
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            (server, ConfluenceApi::new(client))
        }

        /// The requests `server` received with `verb`.
        async fn sent(server: &MockServer, verb: &str) -> Vec<wiremock::Request> {
            server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == verb)
                .collect()
        }

        #[tokio::test]
        async fn a_draft_never_published_is_published_as_version_1() {
            let (server, api) =
                server_with(page("draft", 1, "Draft", Some(&adf("draft body")))).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let update = api.plan_publish("12345").await.unwrap();
            assert_eq!((update.title.as_str(), update.version), ("Draft", 1));
            api.send_page_update(&update).await.unwrap();

            // The draft is read once, without `get-draft`, and its title is
            // looked up among the current and archived pages of its space.
            let reads = sent(&server, "GET").await;
            assert_eq!(reads.len(), 2);
            assert_eq!(reads[0].url.query(), Some("body-format=atlas_doc_format"));
            assert_eq!(
                format!("{}?{}", reads[1].url.path(), reads[1].url.query().unwrap()),
                "/wiki/api/v2/spaces/98765/pages?title=Draft&status=current,archived"
            );
            let body: serde_json::Value = sent(&server, "PUT").await[0].body_json().unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "id": "12345",
                    "status": "current",
                    "title": "Draft",
                    "body": {"representation": "atlas_doc_format", "value": adf("draft body")},
                    "version": {"number": 1, "message": null}
                })
            );
        }

        /// A server whose page 12345 is `status`, titled "Plan", and whose
        /// page 555 (with `holder_status`) holds the title "plan".
        async fn server_with_title_held(
            status: &str,
            holder_status: &str,
        ) -> (MockServer, ConfluenceApi) {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(
                    status,
                    2,
                    "Plan",
                    Some(&adf("body")),
                )))
                .mount(&server)
                .await;
            crate::test_support::mount_space_title_holders(
                &server,
                "98765",
                serde_json::json!([
                    {"id": "12345", "title": "Plan", "status": status},
                    {"id": "555", "title": "plan", "status": holder_status}
                ]),
            )
            .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            (server, ConfluenceApi::new(client))
        }

        #[tokio::test]
        async fn a_draft_whose_title_another_page_holds_is_not_published() {
            for holder_status in ["current", "archived"] {
                let (server, api) = server_with_title_held("draft", holder_status).await;
                let error = api.plan_publish("12345").await.unwrap_err().to_string();
                assert!(
                    error.starts_with(
                        "Page 12345 was not published: its title \"Plan\" is taken in space ENG"
                    ),
                    "{error}"
                );
                assert!(error.contains("page 555 is titled \"plan\""), "{error}");
                assert_eq!(
                    error.contains("archived page 555"),
                    holder_status == "archived",
                    "{error}"
                );
                assert!(
                    error.contains("Give the draft a free title first"),
                    "{error}"
                );
                assert!(sent(&server, "PUT").await.is_empty());
            }
        }

        #[tokio::test]
        async fn a_trashed_page_whose_title_was_taken_is_not_restored() {
            let (server, api) = server_with_title_held("trashed", "current").await;
            let error = api
                .plan_trash_restore("12345")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with(
                    "Page 12345 was not restored from the trash: its title \"Plan\" is taken in \
                     space ENG: page 555"
                ),
                "{error}"
            );
            assert!(error.contains("Rename that page first"), "{error}");
            assert!(sent(&server, "PUT").await.is_empty());
        }

        #[tokio::test]
        async fn a_taken_title_is_reported_when_the_space_key_cannot_be_read() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(
                    "trashed",
                    2,
                    "Plan",
                    Some(&adf("body")),
                )))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/spaces/98765/pages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"results": [{"id": "555", "title": "Plan"}]}),
                ))
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let error = ConfluenceApi::new(client)
                .plan_trash_restore("12345")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("is taken in space with ID 98765: page 555"),
                "{error}"
            );
        }

        #[tokio::test]
        async fn a_title_lookup_failure_stops_the_publish() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(
                    "draft",
                    1,
                    "Plan",
                    Some(&adf("body")),
                )))
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let error = ConfluenceApi::new(client)
                .plan_publish("12345")
                .await
                .unwrap_err();
            assert!(error.to_string().contains("HTTP 404"), "{error}");
        }

        #[tokio::test]
        async fn a_published_page_is_not_published_again() {
            let (server, api) =
                server_with(page("current", 4, "Live", Some(&adf("published")))).await;
            let error = api.plan_publish("12345").await.unwrap_err().to_string();
            assert!(error.contains("already published"), "{error}");
            // The API has no reliable way to publish it (rust-works/jiraiya#104).
            assert!(
                error.contains("The API cannot publish a published page's unpublished changes"),
                "{error}"
            );
            assert!(error.contains("after checking them there"), "{error}");
            // Its editor draft is not read.
            assert_eq!(sent(&server, "GET").await.len(), 1);
        }

        #[tokio::test]
        async fn a_published_live_doc_is_not_sent_to_the_editor_to_publish() {
            let mut live = page("current", 1, "Live", Some(&adf("published")));
            live["subtype"] = serde_json::json!("live");
            let (_server, api) = server_with(live).await;
            let error = api.plan_publish("12345").await.unwrap_err().to_string();
            assert_eq!(
                error,
                "Page 12345 is already published, so nothing was published: only a draft that \
                 has never been published can be. It is a live doc, whose edits Confluence \
                 publishes by itself, about half a minute after they are made"
            );
        }

        #[tokio::test]
        async fn a_trashed_or_archived_page_is_not_published() {
            for status in ["trashed", "archived"] {
                let (_server, api) = server_with(page(status, 2, "T", None)).await;
                let error = api.plan_publish("12345").await.unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref::<AtlassianError>(),
                        Some(AtlassianError::PageNotWritable { .. })
                    ),
                    "{error}"
                );
            }
        }

        #[tokio::test]
        async fn a_draft_without_a_body_is_not_published() {
            let (_server, api) = server_with(page("draft", 1, "T", None)).await;
            let error = api.plan_publish("12345").await.unwrap_err();
            assert!(error.to_string().contains("no body"), "{error}");
        }

        #[tokio::test]
        async fn publishing_a_page_that_cannot_be_read_fails() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let error = ConfluenceApi::new(client)
                .plan_publish("12345")
                .await
                .unwrap_err();
            assert!(error.to_string().contains("404"), "{error}");
        }

        #[tokio::test]
        async fn a_409_to_a_restore_from_the_trash_says_what_it_usually_means() {
            // Issue rust-works/jiraiya#664: Confluence names no reason.
            let refusal = r#"{"errors":[{"status":409,"title":"Unable to restore content"}]}"#;
            for (content_type, collection, holder) in [
                (
                    ConfluenceContentType::Page,
                    "page",
                    "another page of the space",
                ),
                (
                    ConfluenceContentType::BlogPost,
                    "blog post",
                    "another blog post of the space published on the same date",
                ),
            ] {
                let server = MockServer::start().await;
                crate::test_support::mount_space_title_holders(
                    &server,
                    "98765",
                    serde_json::json!([]),
                )
                .await;
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(
                        crate::test_support::content_answer(
                            "777",
                            "98765",
                            ("trashed", 3),
                            "Plan",
                            &serde_json::json!({"version": 1, "type": "doc", "content": []}),
                        ),
                    ))
                    .with_priority(10)
                    .mount(&server)
                    .await;
                Mock::given(method("PUT"))
                    .respond_with(ResponseTemplate::new(409).set_body_string(refusal))
                    .mount(&server)
                    .await;
                let api = ConfluenceApi::new(
                    AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap(),
                );
                let update = api
                    .plan_trash_restore_of(content_type, "777", None)
                    .await
                    .unwrap();
                let error = api.send_page_update(&update).await.unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!(
                        "Confluence refused to restore {collection} 777 from the trash (HTTP \
                         409) without saying why, and nothing was restored. It answers so when \
                         the title the {collection} would come back with, \"Plan\", is held by \
                         {holder}: if so, rename that {collection} or move it to the trash, then \
                         restore again"
                    )
                );
                // Confluence's own answer is kept as the cause.
                assert!(
                    format!("{error:#}").contains("HTTP 409: {\"errors\""),
                    "{error:#}"
                );
                assert!(matches!(
                    error.downcast_ref::<AtlassianError>(),
                    Some(AtlassianError::ApiRequestFailed { status: 409, .. })
                ));
            }
        }

        #[tokio::test]
        async fn another_409_to_a_publish_is_an_api_error() {
            let error = send_answered(ResponseTemplate::new(409).set_body_string("Conflict"))
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("Atlassian API request failed: HTTP 409"),
                "{error}"
            );
        }

        /// Sends the publish of a draft, answered with `response`.
        async fn send_answered(response: ResponseTemplate) -> Result<()> {
            let (server, api) = server_with(page("draft", 1, "T", Some(&adf("a")))).await;
            Mock::given(method("PUT"))
                .respond_with(response)
                .mount(&server)
                .await;
            let update = api.plan_publish("12345").await.unwrap();
            api.send_page_update(&update).await
        }

        #[tokio::test]
        async fn a_version_conflict_on_publish_is_reported_as_one() {
            // Someone published the draft in the meantime.
            let error = send_answered(
                ResponseTemplate::new(409)
                    .set_body_string("Version must be incremented when updating a page"),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<AtlassianError>(),
                    Some(AtlassianError::VersionConflict { based_on: 1, .. })
                ),
                "{error}"
            );
        }

        #[tokio::test]
        async fn other_publish_failures_are_api_errors() {
            let error = send_answered(ResponseTemplate::new(403).set_body_string("Forbidden"))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("HTTP 403"), "{error}");
        }

        #[test]
        fn a_page_update_previews_its_body_as_json() {
            let update = PageUpdate {
                content_type: ConfluenceContentType::Page,
                page_id: "1".to_string(),
                title: "T".to_string(),
                version: 2,
                based_on: 1,
                unchecked: None,
                from_trash: false,
                request: status_update("1", "T".to_string(), adf("x"), 2),
            };
            let json = update.request_json();
            assert_eq!(json["body"]["value"]["type"], "doc");
            assert_eq!(json["version"]["number"], 2);
        }

        #[tokio::test]
        async fn a_trashed_page_is_restored_with_the_next_version() {
            let (server, api) = server_with(page("trashed", 2, "Gone", Some(&adf("old")))).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let update = api.plan_trash_restore("12345").await.unwrap();
            assert_eq!((update.title.as_str(), update.version), ("Gone", 3));
            api.send_page_update(&update).await.unwrap();

            let body: serde_json::Value = sent(&server, "PUT").await[0].body_json().unwrap();
            assert_eq!(body["status"], "current");
            assert_eq!(body["title"], "Gone");
            assert_eq!(body["body"]["value"], adf("old"));
            assert_eq!(body["version"]["number"], 3);
        }

        #[tokio::test]
        async fn a_trashed_page_without_a_body_is_restored_with_an_empty_one() {
            let (_server, api) = server_with(page("trashed", 2, "Gone", None)).await;
            let update = api.plan_trash_restore("12345").await.unwrap();
            assert_eq!(update.request.body.value, EMPTY_ADF);
        }

        #[tokio::test]
        async fn only_a_trashed_page_is_restored_from_the_trash() {
            for status in ["current", "draft", "archived"] {
                let (_server, api) = server_with(page(status, 2, "T", None)).await;
                let error = api.plan_trash_restore("12345").await.unwrap_err();
                assert!(
                    error.to_string().contains("not in the trash"),
                    "{status}: {error}"
                );
            }
        }

        #[tokio::test]
        async fn a_version_is_restored_on_the_server() {
            let (server, api) = server_with(page("current", 5, "Now", None)).await;
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/content/12345/version"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"number": 6, "message": "back"})),
                )
                .expect(1)
                .mount(&server)
                .await;

            let restore = api
                .plan_version_restore("12345", 2, Some("back"), true)
                .await
                .unwrap();
            assert_eq!(
                (
                    restore.title.as_str(),
                    restore.current_version,
                    restore.version
                ),
                ("Now", 5, 2)
            );
            assert_eq!(api.send_version_restore(&restore).await.unwrap(), 6);

            let body: serde_json::Value = sent(&server, "POST").await[0].body_json().unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "operationKey": "restore",
                    "params": {"versionNumber": 2, "message": "back", "restoreTitle": true}
                })
            );
            assert_eq!(restore.request_json(), body);
        }

        #[tokio::test]
        async fn a_version_restore_without_a_message_sends_none() {
            let (_server, api) = server_with(page("current", 3, "T", None)).await;
            let restore = api
                .plan_version_restore("12345", 1, None, false)
                .await
                .unwrap();
            assert_eq!(
                restore.request_json(),
                serde_json::json!({
                    "operationKey": "restore",
                    "params": {"versionNumber": 1, "restoreTitle": false}
                })
            );
        }

        #[tokio::test]
        async fn a_failed_version_restore_is_an_api_error() {
            let (server, api) = server_with(page("current", 3, "T", None)).await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_string("Bad version"))
                .mount(&server)
                .await;
            let restore = api
                .plan_version_restore("12345", 1, None, false)
                .await
                .unwrap();
            let error = api.send_version_restore(&restore).await.unwrap_err();
            assert!(error.to_string().contains("HTTP 400"), "{error}");
        }

        #[tokio::test]
        async fn a_version_restore_is_refused_before_sending() {
            let cases: [(&str, u32, u32, &str); 6] = [
                ("current", 5, 5, "from 1 to 4"),
                ("current", 5, 9, "from 1 to 4"),
                ("current", 5, 0, "from 1 to 4"),
                ("current", 1, 1, "no earlier version"),
                ("trashed", 5, 2, "restore it from the trash first"),
                ("draft", 1, 1, "only the versions of a published page"),
            ];
            for (status, current, version, expected) in cases {
                let (server, api) = server_with(page(status, current, "T", None)).await;
                let error = api
                    .plan_version_restore("12345", version, None, false)
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains(expected),
                    "{status} {current} {version}: {error}"
                );
                assert!(sent(&server, "POST").await.is_empty());
            }
        }

        /// A server whose page 12345 is current at version 5, titled "Now",
        /// and was titled "Plan" at version 2, a title the pages `holders`
        /// of the space hold.
        async fn server_with_old_title(holders: serde_json::Value) -> (MockServer, ConfluenceApi) {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(query_param("version", "2"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(
                    "historical",
                    2,
                    "Plan",
                    None,
                )))
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(page("current", 5, "Now", None)),
                )
                .mount(&server)
                .await;
            crate::test_support::mount_space_title_holders(&server, "98765", holders).await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            (server, ConfluenceApi::new(client))
        }

        /// The GET requests `server` received, with their queries.
        async fn gets(server: &MockServer) -> Vec<String> {
            sent(server, "GET")
                .await
                .iter()
                .map(|r| {
                    let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                    format!("{}{query}", r.url.path())
                })
                .collect()
        }

        #[tokio::test]
        async fn a_version_whose_title_another_page_holds_is_not_restored_with_it() {
            for holder_status in ["current", "archived"] {
                let (server, api) = server_with_old_title(serde_json::json!([
                    {"id": "12345", "title": "Now", "status": "current"},
                    {"id": "555", "title": "plan", "status": holder_status}
                ]))
                .await;
                let error = api
                    .plan_version_restore("12345", 2, None, true)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.starts_with(
                        "Version 2 of page 12345 was not restored: its title \"Plan\" is taken \
                         in space ENG"
                    ),
                    "{error}"
                );
                assert!(error.contains("page 555 is titled \"plan\""), "{error}");
                assert!(
                    error.contains(
                        "Rename that page first, or restore the version without its title"
                    ),
                    "{error}"
                );
                let gets = gets(&server).await;
                assert!(
                    gets.contains(&"/wiki/api/v2/pages/12345?version=2".to_string()),
                    "{gets:?}"
                );
                assert!(
                    gets.iter()
                        .any(|get| get.starts_with("/wiki/api/v2/spaces/98765/pages?title=Plan&")),
                    "{gets:?}"
                );
                assert!(sent(&server, "POST").await.is_empty());
            }
        }

        #[tokio::test]
        async fn a_version_is_restored_with_its_free_title() {
            let (server, api) = server_with_old_title(serde_json::json!([])).await;
            let restore = api
                .plan_version_restore("12345", 2, None, true)
                .await
                .unwrap();
            assert_eq!(restore.title, "Now");
            assert_eq!(restore.restored_title.as_deref(), Some("Plan"));
            assert!(restore.request.params.restore_title);
            assert!(gets(&server)
                .await
                .iter()
                .any(|get| get.starts_with("/wiki/api/v2/spaces/98765/pages?title=Plan&")));
        }

        #[tokio::test]
        async fn a_version_restore_reads_no_old_title_without_restore_title() {
            let (server, api) = server_with_old_title(serde_json::json!([
                {"id": "555", "title": "plan", "status": "current"}
            ]))
            .await;
            let restore = api
                .plan_version_restore("12345", 2, None, false)
                .await
                .unwrap();
            assert_eq!(restore.restored_title, None);
            assert_eq!(restore.current_body, None);
            // The body is read for the inline-comment check.
            assert_eq!(
                gets(&server).await,
                ["/wiki/api/v2/pages/12345?body-format=atlas_doc_format"]
            );
        }

        #[tokio::test]
        async fn a_version_restore_keeps_the_current_body_and_reads_the_old_one() {
            let (server, api) = server_with(page("current", 5, "Now", Some("{\"now\":1}"))).await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(query_param("version", "2"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(
                    "historical",
                    2,
                    "Now",
                    Some("{\"then\":1}"),
                )))
                .with_priority(1)
                .mount(&server)
                .await;
            let restore = api
                .plan_version_restore("12345", 2, None, false)
                .await
                .unwrap();
            assert_eq!(restore.current_body.as_deref(), Some("{\"now\":1}"));
            assert_eq!(
                api.body_at_version_of(ConfluenceContentType::Page, "12345", 2)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("{\"then\":1}")
            );
            assert_eq!(
                gets(&server).await,
                [
                    "/wiki/api/v2/pages/12345?body-format=atlas_doc_format",
                    "/wiki/api/v2/pages/12345?version=2&body-format=atlas_doc_format"
                ]
            );
        }

        #[tokio::test]
        async fn a_version_restore_looks_up_no_unchanged_title() {
            // Version 2 was titled "Now" too, a title page 555 claims to hold.
            let (server, api) = server_with(page("current", 5, "Now", None)).await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/spaces/98765/pages"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"results": [{"id": "555", "title": "Now"}]}),
                    ),
                )
                .with_priority(1)
                .mount(&server)
                .await;
            let restore = api
                .plan_version_restore("12345", 2, None, true)
                .await
                .unwrap();
            assert_eq!(restore.restored_title.as_deref(), Some("Now"));
            assert_eq!(
                gets(&server).await,
                [
                    "/wiki/api/v2/pages/12345?body-format=atlas_doc_format",
                    "/wiki/api/v2/pages/12345?version=2"
                ]
            );
        }

        #[tokio::test]
        async fn a_failed_read_of_the_old_title_stops_the_version_restore() {
            let (server, api) = server_with(page("current", 5, "Now", None)).await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(query_param("version", "2"))
                .respond_with(ResponseTemplate::new(404).set_body_string("No such version"))
                .with_priority(1)
                .mount(&server)
                .await;
            let error = api
                .plan_version_restore("12345", 2, None, true)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("HTTP 404"), "{error:#}");
            assert!(sent(&server, "POST").await.is_empty());
        }

        #[tokio::test]
        async fn a_draft_is_discarded_with_the_draft_flag() {
            let (server, api) = server_with(page("draft", 1, "D", None)).await;
            Mock::given(method("DELETE"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(query_param("draft", "true"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            api.discard_draft("12345").await.unwrap();
        }

        #[tokio::test]
        async fn a_failed_discard_is_an_api_error() {
            let (server, api) = server_with(page("draft", 1, "D", None)).await;
            Mock::given(method("DELETE"))
                .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
                .mount(&server)
                .await;
            let error = api.discard_draft("12345").await.unwrap_err();
            assert!(error.to_string().contains("HTTP 403"), "{error}");
        }

        #[tokio::test]
        async fn only_a_draft_is_discarded() {
            for status in ["current", "trashed"] {
                let (server, api) = server_with(page(status, 1, "P", None)).await;
                let error = api.discard_draft("12345").await.unwrap_err();
                assert!(error.to_string().contains("Page 12345 is"), "{error}");
                assert!(sent(&server, "DELETE").await.is_empty());
            }
        }

        #[test]
        fn a_published_page_is_not_discardable() {
            let page = ConfluenceContentType::Page;
            ensure_discardable(page, "1", "draft").unwrap();
            let published = ensure_discardable(page, "1", "current")
                .unwrap_err()
                .to_string();
            assert!(published.contains("unpublished changes"), "{published}");
            assert!(published.contains("Delete the page"), "{published}");
            let trashed = ensure_discardable(page, "1", "trashed")
                .unwrap_err()
                .to_string();
            assert!(
                trashed.starts_with("Page 1 is trashed, not a draft"),
                "{trashed}"
            );

            let blog = ConfluenceContentType::BlogPost;
            ensure_discardable(blog, "2", "draft").unwrap();
            let published = ensure_discardable(blog, "2", "current")
                .unwrap_err()
                .to_string();
            assert!(
                published.starts_with("Blog post 2 is published"),
                "{published}"
            );
            assert!(
                published.contains("a published blog post's unpublished changes"),
                "{published}"
            );
        }

        #[tokio::test]
        async fn deleting_a_draft_says_to_discard_it() {
            let (server, api) = server_with(page("draft", 1, "D", None)).await;
            let error = api.delete_page("12345", false).await.unwrap_err();
            assert!(
                error.to_string().contains("discard it with `--draft`"),
                "{error}"
            );
            assert!(sent(&server, "DELETE").await.is_empty());
        }

        #[tokio::test]
        async fn deleting_a_missing_page_does_not_mention_drafts() {
            let server = MockServer::start().await;
            Mock::given(method("DELETE"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let error = ConfluenceApi::new(client)
                .delete_page("12345", false)
                .await
                .unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("not found or insufficient permissions"),
                "{message}"
            );
            assert!(!message.contains("draft"), "{message}");
        }

        #[test]
        fn the_version_restore_path_encodes_the_id() {
            assert_eq!(
                version_restore_path("12345").unwrap(),
                "/wiki/rest/api/content/12345/version"
            );
            assert!(version_restore_path("a/b").is_err());
        }
    }

    /// Publishing and restoring blog posts (issue rust-works/jiraiya#250).
    mod blog_lifecycle {
        use super::*;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const BLOG: ConfluenceContentType = ConfluenceContentType::BlogPost;

        /// Blog post 777 of space 98765 as the v2 API returns it, at
        /// `version`, with the web link a post of `date` (`YYYY/MM/DD`) has,
        /// or a draft's link when there is none.
        fn post(status: &str, version: u32, title: &str, date: Option<&str>) -> serde_json::Value {
            let webui = date.map_or_else(
                || "/pages/resumedraft.action?draftId=777".to_string(),
                |date| format!("/spaces/ENG/blog/{date}/777/x"),
            );
            serde_json::json!({
                "id": "777", "title": title, "status": status, "spaceId": "98765",
                "version": {"number": version},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}},
                "_links": {"webui": webui}
            })
        }

        /// A server whose read of blog post 777 returns `post`, whose space
        /// 98765 is ENG, and whose blog posts holding the title are `holders`.
        async fn server_with(
            post: serde_json::Value,
            holders: serde_json::Value,
        ) -> (MockServer, ConfluenceApi) {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(ResponseTemplate::new(200).set_body_json(post))
                .mount(&server)
                .await;
            crate::test_support::mount_space_title_holders(&server, "98765", serde_json::json!([]))
                .await;
            crate::test_support::mount_blog_title_lookup(&server, "98765", holders).await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            (server, ConfluenceApi::new(client))
        }

        /// The blog posts of space 98765 titled Plan: one of 2026-11-29 and
        /// one of 2026-11-30.
        fn holders() -> serde_json::Value {
            serde_json::json!([
                crate::test_support::dated_blog_post("554", "plan", "2026/11/29"),
                crate::test_support::dated_blog_post("555", "Plan", "2026/11/30"),
            ])
        }

        fn noon() -> blog_date::FixedNow {
            blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap())
        }

        #[tokio::test]
        async fn a_draft_blog_post_is_published_to_the_blogposts_collection() {
            let _now = blog_date::fix_now("2026-12-01T12:00:00Z".parse().unwrap());
            let (server, api) = server_with(post("draft", 1, "Plan", None), holders()).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let update = api.plan_publish_of(BLOG, "777", None).await.unwrap();
            assert_eq!(update.content_type, BLOG);
            assert_eq!((update.title.as_str(), update.version), ("Plan", 1));
            assert_eq!(update.unchecked, None);
            api.send_page_update(&update).await.unwrap();

            // Today's date, in the site's time zone, holds no other post
            // titled Plan.
            assert_eq!(
                requested(&server).await,
                [
                    "GET /wiki/api/v2/blogposts/777?body-format=atlas_doc_format",
                    "GET /wiki/rest/api/settings/systemInfo",
                    "GET /wiki/api/v2/spaces/98765/blogposts?title=Plan&status=current&limit=250",
                    "PUT /wiki/api/v2/blogposts/777",
                ]
            );
            let put = &server.received_requests().await.unwrap()[3];
            let body: serde_json::Value = put.body_json().unwrap();
            assert_eq!(body["status"], "current");
            assert_eq!(body["version"]["number"], 1);
            assert_eq!(body["title"], "Plan");
        }

        #[tokio::test]
        async fn publishing_a_blog_post_refuses_a_title_taken_today() {
            let _now = noon();
            let (_server, api) = server_with(post("draft", 1, "Plan", None), holders()).await;
            let error = api
                .plan_publish_of(BLOG, "777", None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "Blog post 777 was not published: its title \"Plan\" is taken in space ENG on \
                 2026-11-30: blog post 555 of that date is titled \"Plan\", and Confluence \
                 allows one blog post per title a day in a space, ignoring case. Give the draft \
                 a free title first (a write keeps it a draft)"
            );
        }

        #[tokio::test]
        async fn publishing_a_blog_post_on_an_unknown_date_leaves_the_title_unchecked() {
            let _now = noon();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(post("draft", 1, "Plan", None)),
                )
                .mount(&server)
                .await;
            // The site's time zone cannot be read, and the space key is not
            // known.
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let update = ConfluenceApi::new(client)
                .plan_publish_of(BLOG, "777", None)
                .await
                .unwrap();
            let unchecked = update.unchecked.unwrap();
            assert!(
                unchecked.starts_with(
                    "the title was not checked against the blog posts of space with ID 98765: \
                     the site's time zone could not be read"
                ),
                "{unchecked}"
            );
            assert!(
                unchecked.ends_with("A space holds one blog post per title a day"),
                "{unchecked}"
            );
            assert!(!requested(&server)
                .await
                .iter()
                .any(|r| r.contains("/blogposts?")));
        }

        #[tokio::test]
        async fn a_published_blog_post_is_not_published_again() {
            let (_server, api) =
                server_with(post("current", 3, "Plan", Some("2026/11/29")), holders()).await;
            let error = api
                .plan_publish_of(BLOG, "777", None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("Blog post 777 is already published, so nothing was published"),
                "{error}"
            );
            assert!(
                error
                    .contains("The API cannot publish a published blog post's unpublished changes"),
                "{error}"
            );
            assert!(error.contains("after checking them there"), "{error}");
        }

        #[tokio::test]
        async fn a_trashed_blog_post_is_not_published() {
            let (_server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/29")), holders()).await;
            let error = api.plan_publish_of(BLOG, "777", None).await.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::PageNotWritable {
                    content_type: ConfluenceContentType::BlogPost,
                    ..
                })
            ));
        }

        #[tokio::test]
        async fn a_trashed_blog_post_is_restored_when_its_dates_title_is_free() {
            let (server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/28")), holders()).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;

            let update = api.plan_trash_restore_of(BLOG, "777", None).await.unwrap();
            assert_eq!((update.version, update.based_on), (4, 3));
            assert_eq!(update.unchecked, None);
            api.send_page_update(&update).await.unwrap();

            // The post's own date is read from its link: no time zone is.
            assert_eq!(
                requested(&server).await,
                [
                    "GET /wiki/api/v2/blogposts/777?body-format=atlas_doc_format",
                    "GET /wiki/api/v2/spaces/98765/blogposts?title=Plan&status=current&limit=250",
                    "PUT /wiki/api/v2/blogposts/777",
                ]
            );
            let put = &server.received_requests().await.unwrap()[2];
            let body: serde_json::Value = put.body_json().unwrap();
            assert_eq!(body["status"], "current");
            assert_eq!(body["version"]["number"], 4);
        }

        #[tokio::test]
        async fn restoring_a_blog_post_refuses_a_title_taken_on_its_date() {
            let (_server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/29")), holders()).await;
            let error = api
                .plan_trash_restore_of(BLOG, "777", None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "Blog post 777 was not restored from the trash: its title \"Plan\" is taken in \
                 space ENG on 2026-11-29: blog post 554 of that date is titled \"plan\", and \
                 Confluence allows one blog post per title a day in a space, ignoring case. \
                 Rename that blog post first, or move it to the trash"
            );
        }

        #[tokio::test]
        async fn restoring_a_blog_post_without_a_dated_link_leaves_the_title_unchecked() {
            let (server, api) = server_with(post("trashed", 3, "Plan", None), holders()).await;
            let update = api.plan_trash_restore_of(BLOG, "777", None).await.unwrap();
            assert_eq!(
                update.unchecked.as_deref(),
                Some(
                    "the title was not checked against the blog posts of space ENG: the blog \
                     post's web link carries no date. A space holds one blog post per title a day"
                )
            );
            assert!(!requested(&server)
                .await
                .iter()
                .any(|r| r.contains("/blogposts?")));
        }

        #[tokio::test]
        async fn only_a_trashed_blog_post_is_restored_from_the_trash() {
            let (_server, api) =
                server_with(post("current", 3, "Plan", Some("2026/11/29")), holders()).await;
            let error = api
                .plan_trash_restore_of(BLOG, "777", None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "Blog post 777 is current, not in the trash: only a trashed blog post can be \
                 restored from it"
            );
        }

        #[tokio::test]
        async fn a_blog_post_moved_on_is_a_blog_post_version_conflict() {
            let (server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/28")), holders()).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(ResponseTemplate::new(409).set_body_string("Version mismatch"))
                .mount(&server)
                .await;
            let update = api.plan_trash_restore_of(BLOG, "777", None).await.unwrap();
            let error = api.send_page_update(&update).await.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    content_type: ConfluenceContentType::BlogPost,
                    based_on: 3,
                    ..
                })
            ));
        }

        /// [`server_with`] for blog post 777, current at version 3 and dated
        /// `date`, whose version 1 was titled `old_title`.
        async fn versioned(date: Option<&str>, old_title: &str) -> (MockServer, ConfluenceApi) {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .and(query_param("version", "1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(post(
                    "historical",
                    1,
                    old_title,
                    None,
                )))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/blogposts/777"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(post("current", 3, "Renamed", date)),
                )
                .mount(&server)
                .await;
            crate::test_support::mount_space_title_holders(&server, "98765", serde_json::json!([]))
                .await;
            crate::test_support::mount_blog_title_lookup(&server, "98765", holders()).await;
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/content/777/version"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"number": 4})),
                )
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            (server, ConfluenceApi::new(client))
        }

        #[tokio::test]
        async fn a_blog_post_version_is_restored_with_its_title_free_on_the_posts_date() {
            let (server, api) = versioned(Some("2026/11/28"), "Plan").await;
            let restore = api
                .plan_version_restore_of(BLOG, "777", 1, Some("back"), true, None)
                .await
                .unwrap();
            assert_eq!(restore.content_type, BLOG);
            assert_eq!(restore.restored_title.as_deref(), Some("Plan"));
            assert_eq!(restore.unchecked, None);
            assert_eq!(api.send_version_restore(&restore).await.unwrap(), 4);
            assert_eq!(
                requested(&server).await,
                [
                    "GET /wiki/api/v2/blogposts/777?body-format=atlas_doc_format",
                    "GET /wiki/api/v2/blogposts/777?version=1",
                    "GET /wiki/api/v2/spaces/98765/blogposts?title=Plan&status=current&limit=250",
                    "POST /wiki/rest/api/content/777/version",
                ]
            );
            let post = &server.received_requests().await.unwrap()[3];
            let body: serde_json::Value = post.body_json().unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "operationKey": "restore",
                    "params": {"versionNumber": 1, "message": "back", "restoreTitle": true}
                })
            );
        }

        #[tokio::test]
        async fn a_blog_post_versions_title_taken_on_its_date_is_refused() {
            let (_server, api) = versioned(Some("2026/11/30"), "Plan").await;
            let error = api
                .plan_version_restore_of(BLOG, "777", 1, None, true, None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "Version 1 of blog post 777 was not restored: its title \"Plan\" is taken in \
                 space ENG on 2026-11-30: blog post 555 of that date is titled \"Plan\", and \
                 Confluence allows one blog post per title a day in a space, ignoring case. \
                 Rename that blog post first, or restore the version without its title"
            );
        }

        #[tokio::test]
        async fn a_blog_post_versions_title_is_unchecked_without_a_dated_link() {
            let (_server, api) = versioned(None, "Plan").await;
            let restore = api
                .plan_version_restore_of(BLOG, "777", 1, None, true, None)
                .await
                .unwrap();
            assert!(restore
                .unchecked
                .unwrap()
                .contains("the blog post's web link carries no date"));
        }

        #[tokio::test]
        async fn a_blog_post_versions_unchanged_title_is_not_looked_up() {
            let (server, api) = versioned(Some("2026/11/30"), "Renamed").await;
            let restore = api
                .plan_version_restore_of(BLOG, "777", 1, None, true, None)
                .await
                .unwrap();
            assert_eq!(restore.restored_title.as_deref(), Some("Renamed"));
            assert_eq!(requested(&server).await.len(), 2);
        }

        #[tokio::test]
        async fn a_blog_post_version_restore_names_the_blog_post() {
            let (_server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/28")), holders()).await;
            let trashed = api
                .plan_version_restore_of(BLOG, "777", 1, None, false, None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                trashed,
                "Blog post 777 is trashed: restore it from the trash first, then restore the \
                 version"
            );

            let (_server, api) = server_with(post("draft", 1, "Plan", None), holders()).await;
            let draft = api
                .plan_version_restore_of(BLOG, "777", 1, None, false, None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                draft,
                "Blog post 777 is draft: only the versions of a published blog post can be \
                 restored"
            );

            let (_server, api) =
                server_with(post("current", 1, "Plan", Some("2026/11/28")), holders()).await;
            let first = api
                .plan_version_restore_of(BLOG, "777", 1, None, false, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                first.starts_with("Blog post 777 has only version 1"),
                "{first}"
            );

            let (_server, api) = versioned(Some("2026/11/28"), "Plan").await;
            let later = api
                .plan_version_restore_of(BLOG, "777", 3, None, false, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                later.starts_with("Cannot restore version 3 of blog post 777"),
                "{later}"
            );
        }

        #[tokio::test]
        async fn a_blog_post_versions_body_is_read_from_the_blogposts_collection() {
            let (server, api) = versioned(Some("2026/11/28"), "Plan").await;
            let body = api.body_at_version_of(BLOG, "777", 1).await.unwrap();
            assert_eq!(
                body.as_deref(),
                Some("{\"version\":1,\"type\":\"doc\",\"content\":[]}")
            );
            assert_eq!(
                requested(&server).await,
                ["GET /wiki/api/v2/blogposts/777?version=1&body-format=atlas_doc_format"]
            );
        }

        #[tokio::test]
        async fn a_blog_post_update_that_cannot_be_sent_names_the_blog_post() {
            let (_server, api) =
                server_with(post("trashed", 3, "Plan", Some("2026/11/28")), holders()).await;
            let update = api.plan_trash_restore_of(BLOG, "777", None).await.unwrap();
            let (_server, api) = versioned(Some("2026/11/28"), "Plan").await;
            let restore = api
                .plan_version_restore_of(BLOG, "777", 1, None, false, None)
                .await
                .unwrap();

            // Nothing listens on port 1, so neither request reaches a server.
            let offline = ConfluenceApi::new(
                AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap(),
            );
            let error = offline.send_page_update(&update).await.unwrap_err();
            assert_eq!(error.to_string(), "Failed to update Confluence blog post");
            let error = offline.send_version_restore(&restore).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Failed to restore Confluence blog post version"
            );
        }

        #[tokio::test]
        async fn a_missing_blog_post_is_not_published() {
            let server = MockServer::start().await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let error = ConfluenceApi::new(client)
                .plan_publish_of(BLOG, "777", None)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("404"), "{error:#}");
        }
    }

    // ── Tasks ──────────────────────────────────────────────────────

    fn task_json(id: &str, status: &str) -> serde_json::Value {
        let body = serde_json::json!({
            "type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": format!("Task {id}")}]}]
        })
        .to_string();
        serde_json::json!({
            "id": id,
            "localId": format!("l{id}"),
            "status": status,
            "spaceId": "100",
            "pageId": "200",
            "body": {"atlas_doc_format": {"representation": "atlas_doc_format", "value": body}}
        })
    }

    async fn task_api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    #[tokio::test]
    async fn list_tasks_sends_every_filter_and_reads_the_cursor() {
        use wiremock::matchers::{method, path, query_param};
        let (server, api) = task_api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .and(query_param("body-format", "atlas_doc_format"))
            .and(query_param("limit", "10"))
            .and(query_param("status", "incomplete"))
            .and(query_param("assigned-to", "acc:1"))
            .and(query_param("created-by", "acc-2"))
            .and(query_param("completed-by", "acc-3"))
            .and(query_param("space-id", "100"))
            .and(query_param("page-id", "200"))
            .and(query_param("blogpost-id", "300"))
            .and(query_param("due-at-from", "1"))
            .and(query_param("due-at-to", "2"))
            .and(query_param("created-at-from", "3"))
            .and(query_param("created-at-to", "4"))
            .and(query_param("completed-at-from", "5"))
            .and(query_param("completed-at-to", "6"))
            .and(query_param("cursor", "a b"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [task_json("1", "incomplete")],
                    "_links": {"next": "/wiki/api/v2/tasks?limit=10&cursor=next%2Bone"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let filter = TaskFilter {
            status: Some(TaskStatus::Incomplete),
            assigned_to: Some("acc:1".into()),
            created_by: Some("acc-2".into()),
            completed_by: Some("acc-3".into()),
            space_id: Some("100".into()),
            page_id: Some("200".into()),
            blog_post_id: Some("300".into()),
            due_from: Some(1),
            due_to: Some(2),
            created_from: Some(3),
            created_to: Some(4),
            completed_from: Some(5),
            completed_to: Some(6),
        };
        let page = api.list_tasks(&filter, Some("a b"), 10).await.unwrap();
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.results[0].id, "1");
        assert_eq!(page.results[0].text, "Task 1");
        assert_eq!(page.next_cursor.as_deref(), Some("next+one"));
    }

    #[tokio::test]
    async fn list_tasks_with_limit_zero_follows_every_next_link() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        let (server, api) = task_api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .and(query_param("limit", "250"))
            .and(query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [task_json("1", "incomplete")],
                    "_links": {"next": "/wiki/api/v2/tasks?limit=250&cursor=c2"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .and(query_param("cursor", "c2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [task_json("2", "complete")]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let page = api
            .list_tasks(&TaskFilter::default(), None, 0)
            .await
            .unwrap();
        let ids: Vec<&str> = page.results.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert!(page.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_tasks_reports_an_api_error() {
        let (server, api) = task_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("bad"))
            .mount(&server)
            .await;
        let err = api
            .list_tasks(&TaskFilter::default(), None, 25)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("400"), "{err:#}");
    }

    #[tokio::test]
    async fn resolve_task_query_looks_up_me_once_and_the_space_key() {
        use wiremock::matchers::{method, path, query_param};
        let (server, api) = task_api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/rest/api/user/current"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": "acc-me", "displayName": "Me", "type": "known"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "100", "key": "ENG"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let query = TaskQuery {
            status: Some(TaskStatus::Complete),
            assignee: Some("me".into()),
            created_by: Some(" ME ".into()),
            completed_by: Some(" acc-3 ".into()),
            space: Some("ENG".into()),
            page_id: Some("200".into()),
            blog_post_id: None,
            due_from: Some("2026-12-31".into()),
            due_to: Some("2026-12-31".into()),
            created_from: None,
            created_to: Some("2026-12-31T00:00:00Z".into()),
            completed_from: None,
            completed_to: None,
        };
        let filter = api.resolve_task_query(&query).await.unwrap();
        assert_eq!(
            filter,
            TaskFilter {
                status: Some(TaskStatus::Complete),
                assigned_to: Some("acc-me".into()),
                created_by: Some("acc-me".into()),
                completed_by: Some("acc-3".into()),
                space_id: Some("100".into()),
                page_id: Some("200".into()),
                blog_post_id: None,
                due_from: Some(1_798_675_200_000),
                due_to: Some(1_798_675_200_000 + 86_400_000 - 1),
                created_from: None,
                created_to: Some(1_798_675_200_000),
                completed_from: None,
                completed_to: None,
            }
        );
    }

    #[tokio::test]
    async fn resolve_task_query_rejects_a_bad_date_before_any_request() {
        let (server, api) = task_api().await;
        let query = TaskQuery {
            assignee: Some("me".into()),
            space: Some("ENG".into()),
            completed_to: Some("yesterday".into()),
            ..TaskQuery::default()
        };
        let err = api.resolve_task_query(&query).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Invalid completed-to date"),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_task_query_rejects_blank_values_before_any_request() {
        let (server, api) = task_api().await;
        let cases = [
            (
                TaskQuery {
                    space: Some(" ".into()),
                    ..TaskQuery::default()
                },
                "space key",
            ),
            (
                TaskQuery {
                    assignee: Some(String::new()),
                    ..TaskQuery::default()
                },
                "assignee",
            ),
            (
                TaskQuery {
                    page_id: Some("\t".into()),
                    ..TaskQuery::default()
                },
                "page ID",
            ),
        ];
        for (query, what) in cases {
            let err = api.resolve_task_query(&query).await.unwrap_err();
            assert_eq!(err.to_string(), format!("The {what} filter is empty"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_task_query_without_filters_sends_nothing() {
        let (server, api) = task_api().await;
        let filter = api.resolve_task_query(&TaskQuery::default()).await.unwrap();
        assert_eq!(filter, TaskFilter::default());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn current_account_id_requires_an_account_id() {
        let (server, api) = task_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user/current"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": " ", "username": "me", "displayName": "Me"}),
            ))
            .mount(&server)
            .await;
        let err = api.current_account_id().await.unwrap_err();
        assert!(err.to_string().contains("account ID"), "{err}");
    }

    #[tokio::test]
    async fn get_task_fetches_one_task_with_its_body() {
        use wiremock::matchers::{method, path, query_param};
        let (server, api) = task_api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/42"))
            .and(query_param("body-format", "atlas_doc_format"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("42", "complete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let task = api.get_task("42").await.unwrap();
        assert_eq!(task.status, "complete");
        assert_eq!(task.text, "Task 42");
        assert_eq!(task.local_id.as_deref(), Some("l42"));
    }

    #[tokio::test]
    async fn task_ids_must_be_one_path_segment() {
        let (server, api) = task_api().await;
        for err in [
            api.get_task("1/2").await.unwrap_err(),
            api.set_task_status("../x", TaskStatus::Complete)
                .await
                .unwrap_err(),
        ] {
            assert!(err.to_string().contains("Invalid task ID"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn set_task_status_puts_only_the_status() {
        use wiremock::matchers::{body_json, method, path, query_param};
        let (server, api) = task_api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/42"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("42", "incomplete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/tasks/42"))
            .and(query_param("body-format", "atlas_doc_format"))
            .and(body_json(serde_json::json!({"status": "complete"})))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("42", "complete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let change = api
            .set_task_status("42", TaskStatus::Complete)
            .await
            .unwrap();
        assert!(change.changed);
        assert_eq!(change.task.status, "complete");
        assert_eq!(change.task.text, "Task 42");
    }

    #[tokio::test]
    async fn set_task_status_sends_no_update_when_nothing_changes() {
        let (server, api) = task_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/tasks/42"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("42", "incomplete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let change = api
            .set_task_status("42", TaskStatus::Incomplete)
            .await
            .unwrap();
        assert!(!change.changed);
        assert_eq!(change.task.status, "incomplete");
    }

    #[tokio::test]
    async fn update_task_status_reports_an_unknown_task() {
        let (server, api) = task_api().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/tasks/9"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(
                serde_json::json!({"errors": [{"status": 404, "title": "Could not find task with id [9]"}]}),
            ))
            .mount(&server)
            .await;
        let err = api
            .update_task_status("9", TaskStatus::Complete)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    // ── Blog posts ─────────────────────────────────────────────────

    /// A mock site holding blog post `777` (version 2, in space `98765` =
    /// `ENG`) and answering every request it receives with `ok` unless mounted
    /// otherwise.
    async fn setup_blog_mock() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 2},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                    }}
                })),
            )
            .mount(&server)
            .await;
        // The read a rename makes for the post's date, without the body. A
        // test's own read of the post takes precedence.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param_is_missing("body-format"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "_links": {"webui": "/spaces/ENG/blog/2026/11/30/777/Release+notes"}
                })),
            )
            .with_priority(10)
            .mount(&server)
            .await;
        // No other blog post of the space holds a title it is renamed to.
        crate::test_support::mount_blog_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// The requests `server` received other than `GET`s, as method, path and
    /// query, and JSON body.
    async fn sent_writes(
        server: &wiremock::MockServer,
    ) -> Vec<(String, Option<serde_json::Value>)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                (
                    format!("{} {}{query}", r.method, r.url.path()),
                    r.body_json().ok(),
                )
            })
            .collect()
    }

    #[test]
    fn content_types_name_their_collections() {
        assert_eq!(ConfluenceContentType::Page.collection(), "pages");
        assert_eq!(ConfluenceContentType::BlogPost.collection(), "blogposts");
        assert_eq!(ConfluenceContentType::Page.as_str(), "page");
        assert_eq!(ConfluenceContentType::BlogPost.as_str(), "blogpost");
        assert_eq!(ConfluenceContentType::BlogPost.to_string(), "blog post");
        assert!(ConfluenceContentType::default().is_page());
    }

    #[tokio::test]
    async fn get_blog_post_reads_the_blogposts_collection() {
        let (_server, api) = setup_blog_mock().await;
        let item = api.get_blog_post("777").await.unwrap();
        assert_eq!(item.id, "777");
        assert_eq!(item.title, "Release notes");
        assert!(
            matches!(
                &item.metadata,
                ContentMetadata::Confluence {
                    content_type: ConfluenceContentType::BlogPost,
                    space_key,
                    version: Some(2),
                    parent_id: None,
                    ..
                } if space_key == "ENG"
            ),
            "{:?}",
            item.metadata
        );
    }

    #[tokio::test]
    async fn a_blog_post_without_an_adf_body_reads_as_bodiless() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/778"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "778", "title": "Empty", "status": "current",
                    "spaceId": "98765", "body": {}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap(),
        );
        let item = api.get_blog_post("778").await.unwrap();
        assert_eq!(item.title, "Empty");
        assert!(item.body_adf.is_none());
    }

    #[tokio::test]
    async fn blog_post_requests_that_cannot_be_sent_name_the_blog_post() {
        let api = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap(),
        );
        let err = api.get_blog_post("777").await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to fetch Confluence blog post"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn the_blog_post_api_verifies_auth_like_the_page_api() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user/current"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"displayName": "Alice", "accountId": "abc123"}),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap(),
        );
        let blog = api.content(ConfluenceContentType::BlogPost);
        assert_eq!(blog.verify_auth().await.unwrap(), "Alice");
    }

    /// At TRACE level, reading and updating a blog post log the ADF fetched
    /// and the ADF sent.
    #[test]
    fn blog_post_reads_and_updates_trace_their_adf() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (server, api) = rt.block_on(setup_blog_mock());
        rt.block_on(
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .mount(&server),
        );
        let blog = api.content(ConfluenceContentType::BlogPost);
        let logs = crate::test_support::capture_at(tracing::Level::TRACE, || {
            rt.block_on(blog.update_content("777", &ValidatedAdfDocument::empty(), None, None))
                .unwrap();
        });
        assert!(logs.contains("Fetched Confluence content"), "{logs}");
        assert!(logs.contains("Original ADF from Confluence"), "{logs}");
        assert!(logs.contains("Updating Confluence content"), "{logs}");
        assert!(logs.contains("ADF body for update"), "{logs}");
    }

    #[tokio::test]
    async fn a_blog_post_is_not_read_as_a_page() {
        let (_server, api) = setup_blog_mock().await;
        let err = api.get_content("777").await.unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    #[tokio::test]
    async fn updating_a_blog_post_puts_to_the_blogposts_collection() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let blog = api.content(ConfluenceContentType::BlogPost);
        assert_eq!(blog.content_type(), ConfluenceContentType::BlogPost);
        assert_eq!(blog.backend_name(), "confluence");
        blog.update_content("777", &ValidatedAdfDocument::empty(), Some("New"), Some(2))
            .await
            .unwrap();

        let sent = sent_writes(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "PUT /wiki/api/v2/blogposts/777");
        let body = sent[0].1.as_ref().unwrap();
        assert_eq!(body["id"], "777");
        assert_eq!(body["status"], "current");
        assert_eq!(body["title"], "New");
        assert_eq!(body["version"]["number"], 3);
        assert_eq!(body["body"]["representation"], "atlas_doc_format");
    }

    #[tokio::test]
    async fn create_blog_post_posts_to_the_blogposts_collection() {
        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "888"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let id = api
            .create_blog_post(
                "ENG",
                "Launch",
                &ValidatedAdfDocument::empty(),
                PageStatus::Draft,
            )
            .await
            .unwrap();
        assert_eq!(id, "888");

        let sent = sent_writes(&server).await;
        assert_eq!(sent[0].0, "POST /wiki/api/v2/blogposts");
        let body = sent[0].1.as_ref().unwrap();
        assert_eq!(body["spaceId"], "98765");
        assert_eq!(body["title"], "Launch");
        assert_eq!(body["status"], "draft");
        assert_eq!(body["body"]["representation"], "atlas_doc_format");
        assert!(body.get("parentId").is_none(), "{body}");
    }

    #[tokio::test]
    async fn a_blog_post_is_not_created_under_a_parent() {
        let (server, api) = setup_blog_mock().await;
        let err = api
            .create_content(
                ConfluenceContentType::BlogPost,
                "ENG",
                "Launch",
                &ValidatedAdfDocument::empty(),
                Some("5"),
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no parent page"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_blog_post_trashes_or_purges_it() {
        let (server, api) = setup_blog_mock().await;
        // The read that precedes a delete, without a body.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "777", "status": "current"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        api.delete_blog_post("777", false).await.unwrap();
        api.delete_blog_post("777", true).await.unwrap();
        let sent: Vec<String> = sent_writes(&server)
            .await
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(
            sent,
            [
                "DELETE /wiki/api/v2/blogposts/777",
                // A purge of current content trashes it first.
                "DELETE /wiki/api/v2/blogposts/777",
                "DELETE /wiki/api/v2/blogposts/777?purge=true"
            ]
        );
    }

    #[tokio::test]
    async fn delete_blog_post_refuses_a_draft_and_purges_a_trashed_one() {
        let server = wiremock::MockServer::start().await;
        for (id, status) in [("1", "draft"), ("2", "trashed")] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/blogposts/{id}"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": id, "status": status})),
                )
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);

        let err = api.delete_blog_post("1", true).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Blog post 1 is a draft that has never been published"),
            "{err}"
        );
        assert!(
            err.to_string().contains("discard it with `--draft`"),
            "{err}"
        );
        let err = api.delete_blog_post("2", false).await.unwrap_err();
        assert!(err.to_string().contains("already in the trash"), "{err}");
        api.delete_blog_post("2", true).await.unwrap();

        let sent: Vec<String> = sent_writes(&server)
            .await
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(sent, ["DELETE /wiki/api/v2/blogposts/2?purge=true"]);
    }

    /// A server holding blog post 777 in `status`.
    async fn blog_post_in(status: &str) -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "777", "status": status})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    #[tokio::test]
    async fn a_draft_blog_post_is_discarded_with_the_draft_flag() {
        let (server, api) = blog_post_in("draft").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("draft", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        api.discard_content(ConfluenceContentType::BlogPost, "777")
            .await
            .unwrap();
        let sent: Vec<String> = sent_writes(&server)
            .await
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(sent, ["DELETE /wiki/api/v2/blogposts/777?draft=true"]);
    }

    #[tokio::test]
    async fn only_a_draft_blog_post_is_discarded() {
        for (status, expected) in [
            ("current", "Blog post 777 is published"),
            ("trashed", "Blog post 777 is trashed, not a draft"),
        ] {
            let (server, api) = blog_post_in(status).await;
            let err = api
                .discard_content(ConfluenceContentType::BlogPost, "777")
                .await
                .unwrap_err();
            assert!(err.to_string().starts_with(expected), "{err}");
            assert!(sent_writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn discarding_a_missing_blog_post_names_it() {
        let (server, api) = setup_blog_mock().await;
        let err = api
            .discard_content(ConfluenceContentType::BlogPost, "999")
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Blog post 999 not found"),
            "{err}"
        );
        assert!(sent_writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_failed_blog_post_discard_names_the_blog_post() {
        let (server, api) = blog_post_in("draft").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = api
            .discard_content(ConfluenceContentType::BlogPost, "777")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Blog post 777 not found or insufficient permissions"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn delete_blog_post_names_a_missing_blog_post() {
        let (_server, api) = setup_blog_mock().await;
        let err = api.delete_blog_post("999", false).await.unwrap_err();
        assert!(
            err.to_string().starts_with("Blog post 999 not found"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn listed_blog_posts_are_given_the_keys_of_their_spaces() {
        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "title": "A", "spaceId": "20"},
                        {"id": "2", "title": "B", "spaceId": "10"},
                        {"id": "3", "title": "C", "spaceId": "20"},
                        {"id": "4", "title": "D"}
                    ]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("ids", "10,20"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "20", "key": "ENG"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let posts = api
            .list_blog_posts_by_key(None, None, None, None, 25)
            .await
            .unwrap();
        let keys: Vec<Option<&str>> = posts
            .results
            .iter()
            .map(|post| post.space_key.as_deref())
            .collect();
        // The space that was not returned, and the post with no space, have none.
        assert_eq!(keys, [Some("ENG"), None, Some("ENG"), None]);
    }

    #[tokio::test]
    async fn blog_posts_are_listed_when_their_spaces_cannot_be_read() {
        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": "1", "title": "A", "spaceId": "20"}]}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let posts = api
            .list_blog_posts_by_key(None, None, None, None, 25)
            .await
            .unwrap();
        assert_eq!(posts.results[0].space_id.as_deref(), Some("20"));
        assert_eq!(posts.results[0].space_key, None);
    }

    #[tokio::test]
    async fn list_blog_posts_of_a_space_passes_the_filters() {
        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/98765/blogposts",
            ))
            .and(wiremock::matchers::query_param("limit", "5"))
            .and(wiremock::matchers::query_param("status", "trashed"))
            .and(wiremock::matchers::query_param("sort", "-created-date"))
            .and(wiremock::matchers::query_param("cursor", "c1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "777", "title": "Release notes", "status": "trashed",
                                 "spaceId": "98765", "authorId": "a1",
                                 "createdAt": "2026-01-02T03:04:05Z"}],
                    "_links": {"next": "/wiki/api/v2/spaces/98765/blogposts?cursor=c2&limit=5"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let posts = api
            .list_blog_posts(
                Some("98765"),
                Some("trashed"),
                Some("-created-date"),
                Some("c1"),
                5,
            )
            .await
            .unwrap();
        assert_eq!(posts.results.len(), 1);
        assert_eq!(posts.results[0].id, "777");
        assert_eq!(posts.results[0].status, "trashed");
        assert_eq!(posts.results[0].space_id.as_deref(), Some("98765"));
        assert_eq!(posts.results[0].author_id.as_deref(), Some("a1"));
        assert_eq!(posts.next_cursor.as_deref(), Some("c2"));
    }

    #[tokio::test]
    async fn list_blog_posts_of_every_space_drains_with_limit_zero() {
        let (server, api) = setup_blog_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .and(wiremock::matchers::query_param("cursor", "c2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "2", "title": "Second"}]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .and(wiremock::matchers::query_param("limit", "250"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "title": "First"}],
                    "_links": {"next": "/wiki/api/v2/blogposts?cursor=c2&limit=250"}
                })),
            )
            .mount(&server)
            .await;
        let posts = api
            .list_blog_posts(None, None, None, None, 0)
            .await
            .unwrap();
        let ids: Vec<&str> = posts.results.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert!(posts.next_cursor.is_none());
    }

    #[tokio::test]
    async fn list_blog_posts_refuses_drafts_before_any_request() {
        let (server, api) = setup_blog_mock().await;
        let err = api
            .list_blog_posts(None, Some("current, Draft"), None, None, 25)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("cannot list draft blog posts"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stale_blog_post_update_names_the_blog_post() {
        use crate::atlassian::api::AtlassianApi;

        let (server, api) = setup_blog_mock().await;
        let err = api
            .content(ConfluenceContentType::BlogPost)
            .update_content("777", &ValidatedAdfDocument::empty(), None, Some(1))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Version conflict: blog post 777 changed after version 1"),
            "{err}"
        );
        assert!(sent_writes(&server).await.is_empty());
    }

    // ── Blog post history, comments and labels (#128) ──────────────

    /// The paths of the `GET`s `server` received.
    async fn got_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::GET)
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_blog_posts_history_and_versions_come_from_the_blogposts_collection() {
        let (server, api) = setup_blog_mock().await;
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/777",
            serde_json::json!({"id": "777", "title": "Release notes", "status": "current",
                               "spaceId": "98765", "version": {"number": 2}}),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/777/versions",
            serde_json::json!({"results": [{"number": 2}, {"number": 1}]}),
        )
        .await;
        let metadata = api
            .get_metadata_of(ConfluenceContentType::BlogPost, "777")
            .await
            .unwrap();
        assert_eq!(metadata.current_version, Some(2));
        let (versions, truncated) = api
            .list_versions_of(ConfluenceContentType::BlogPost, "777", None, 0)
            .await
            .unwrap();
        assert_eq!(versions.len(), 2);
        assert!(!truncated);
        let item = api
            .get_content_at_version(ConfluenceContentType::BlogPost, "777", 1)
            .await
            .unwrap();
        assert!(matches!(
            item.metadata,
            ContentMetadata::Confluence {
                content_type: ConfluenceContentType::BlogPost,
                ..
            }
        ));
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .any(|r| r.url.path() == "/wiki/api/v2/blogposts/777"
                    && r.url.query().is_some_and(|q| q.contains("version=1"))),
            "{requests:?}"
        );
        assert!(!got_paths(&server)
            .await
            .iter()
            .any(|p| p.contains("/pages/")));
    }

    #[tokio::test]
    async fn a_blog_posts_comments_and_labels_are_listed_from_the_blogposts_collection() {
        let (server, api) = setup_blog_mock().await;
        for kind in ["footer-comments", "inline-comments"] {
            mount_get(
                &server,
                &format!("/wiki/api/v2/blogposts/777/{kind}"),
                serde_json::json!({"results": [{"id": kind, "version": {"number": 1}}]}),
            )
            .await;
        }
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/777/labels",
            serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
        )
        .await;
        let blog = ConfluenceContentType::BlogPost;
        let footer = api
            .get_comments_of(blog, "777", CommentKind::Footer)
            .await
            .unwrap();
        assert_eq!(footer[0].id, "footer-comments");
        assert_eq!(footer[0].kind, CommentKind::Footer);
        let inline = api
            .get_comments_of(blog, "777", CommentKind::Inline)
            .await
            .unwrap();
        assert_eq!(inline[0].id, "inline-comments");
        assert_eq!(inline[0].kind, CommentKind::Inline);
        let labels = api.get_labels_of(blog, "777").await.unwrap();
        assert_eq!(labels[0].name, "news");
        assert!(!got_paths(&server)
            .await
            .iter()
            .any(|p| p.contains("/pages/")));
    }

    #[tokio::test]
    async fn a_comment_on_a_blog_post_names_it_as_blog_post_id() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/777",
            serde_json::json!({
                "id": "777", "title": "Release notes", "status": "current",
                "spaceId": "98765", "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"ship it, ship it\"}]}]}"}}
            }),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/spaces/98765",
            serde_json::json!({"key": "ENG"}),
        )
        .await;
        for kind in ["footer-comments", "inline-comments"] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(format!("/wiki/api/v2/{kind}")))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": kind})),
                )
                .mount(&server)
                .await;
        }
        let api = mock_confluence_api(&server);
        let blog = ConfluenceContentType::BlogPost;
        let body = ValidatedAdfDocument::empty();
        let footer = api.add_comment_to(blog, "777", &body).await.unwrap();
        assert_eq!(footer.as_deref(), Some("footer-comments"));

        let err = api
            .resolve_anchor_in(blog, "777", "ship it", None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("2 times on blog post 777"),
            "{err}"
        );
        let anchor = api
            .resolve_anchor_in(blog, "777", "ship it", Some(2))
            .await
            .unwrap();
        assert_eq!((anchor.match_index, anchor.match_count), (1, 2));
        let inline = api
            .add_inline_comment_to(blog, "777", &body, &anchor)
            .await
            .unwrap();
        assert_eq!(inline.as_deref(), Some("inline-comments"));

        let posts = sent_writes(&server).await;
        assert_eq!(posts.len(), 2);
        for (request, body) in &posts {
            let body = body.as_ref().unwrap();
            assert_eq!(body["blogPostId"], "777", "{request}");
            assert!(body.get("pageId").is_none(), "{request}: {body}");
        }
        assert_eq!(
            posts[1].1.as_ref().unwrap()["inlineCommentProperties"]["textSelectionMatchIndex"],
            1
        );
    }

    #[tokio::test]
    async fn a_comment_on_a_page_still_names_it_as_page_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c1"})),
            )
            .mount(&server)
            .await;
        let api = mock_confluence_api(&server);
        api.add_page_comment("12345", &ValidatedAdfDocument::empty())
            .await
            .unwrap();
        let posts = sent_writes(&server).await;
        let body = posts[0].1.as_ref().unwrap();
        assert_eq!(body["pageId"], "12345");
        assert!(body.get("blogPostId").is_none(), "{body}");
    }

    #[tokio::test]
    async fn a_failed_label_removal_from_a_blog_post_names_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .and(wiremock::matchers::query_param("name", "old"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .and(wiremock::matchers::query_param("name", "gone"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let api = mock_confluence_api(&server);
        let err = api
            .remove_labels_from(
                ConfluenceContentType::BlogPost,
                "777",
                &["old".to_string(), "gone".to_string()],
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Removed 1 of 2 label(s) from blog post 777"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_blog_post_comment_that_cannot_be_sent_names_the_blog_post() {
        // Nothing listens on port 1.
        let api = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap(),
        );
        let err = api
            .add_comment_to(
                ConfluenceContentType::BlogPost,
                "777",
                &ValidatedAdfDocument::empty(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to add Confluence blog post comment"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn an_anchor_in_a_blog_post_whose_body_is_not_adf_names_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/777",
            serde_json::json!({
                "id": "777", "title": "Release notes", "status": "current",
                "spaceId": "98765", "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"type\":\"doc\",\"content\":7}"}}
            }),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/spaces/98765",
            serde_json::json!({"key": "ENG"}),
        )
        .await;
        let api = mock_confluence_api(&server);
        let err = api
            .resolve_anchor_in(ConfluenceContentType::BlogPost, "777", "x", None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to parse blog post ADF for anchor resolution"),
            "{err:#}"
        );
    }

    /// At DEBUG level, a versioned read logs what it fetched.
    #[test]
    fn a_versioned_blog_post_read_logs_what_it_fetched() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_server, api) = rt.block_on(setup_blog_mock());
        let logs = crate::test_support::capture_at(tracing::Level::DEBUG, || {
            rt.block_on(api.get_content_at_version(ConfluenceContentType::BlogPost, "777", 1))
                .unwrap();
        });
        assert!(
            logs.contains("Fetched Confluence content at specific version"),
            "{logs}"
        );
        assert!(logs.contains("blogpost"), "{logs}");
    }

    // ── rust-works/jiraiya#166: folders ────────────────────────────────

    mod folders {
        use super::*;
        use crate::test_support::{
            folder_json, mount_folder, mount_folder_space, mount_folder_titles, mount_parent,
            FOLDER_TITLE_SEARCH,
        };
        use wiremock::matchers::{body_json, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// The CQL of each search for the folders holding a title, in order.
        async fn folder_title_searches(server: &MockServer) -> Vec<String> {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter_map(|r| {
                    r.url
                        .query_pairs()
                        .find(|(key, _)| key == FOLDER_TITLE_SEARCH.0)
                        .map(|(_, cql)| cql.into_owned())
                })
                .filter(|cql| cql.contains(FOLDER_TITLE_SEARCH.1))
                .collect()
        }

        fn folder_api(server: &MockServer) -> ConfluenceApi {
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
        }

        /// Mocks the create of a folder, answering with folder 555.
        async fn mount_folder_create(server: &MockServer, expected: serde_json::Value) {
            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/folders"))
                .and(body_json(expected))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(folder_json("555", "current")),
                )
                .expect(1)
                .mount(server)
                .await;
        }

        #[tokio::test]
        async fn a_folder_is_created_under_its_parent() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            mount_parent(&server, "100", "current", 98765, "ENG").await;
            mount_folder_create(
                &server,
                serde_json::json!({"spaceId": "98765", "title": "Plans", "parentId": "100"}),
            )
            .await;
            let api = folder_api(&server);

            let new = api
                .check_new_folder("ENG", "Plans", Some("100"))
                .await
                .unwrap();
            let folder = api.create_folder(&new).await.unwrap();

            assert_eq!(folder.id, "555");
            assert_eq!(folder.space_key.as_deref(), Some("ENG"));
            assert_eq!(folder.parent_id.as_deref(), Some("100"));
            assert_eq!(folder.parent_type.as_deref(), Some("page"));
            assert_eq!(
                folder.url,
                Some(format!("{}/wiki/spaces/ENG/folder/555", server.uri()))
            );
            assert!(folder.ancestors.is_empty());
        }

        #[tokio::test]
        async fn a_folder_without_a_parent_sends_none_and_reads_no_parent() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            mount_folder_create(
                &server,
                serde_json::json!({"spaceId": "98765", "title": "Plans"}),
            )
            .await;
            let api = folder_api(&server);

            let new = api.check_new_folder("ENG", "Plans", None).await.unwrap();
            api.create_folder(&new).await.unwrap();

            let paths = requested_paths(&server).await;
            assert!(
                !paths.iter().any(|p| p.starts_with("/wiki/rest/api/content")
                    && p != "/wiki/rest/api/content/search"),
                "{paths:?}"
            );
        }

        #[tokio::test]
        async fn a_blank_or_long_folder_title_is_refused_before_any_request() {
            let server = MockServer::start().await;
            let api = folder_api(&server);
            for (title, expected) in [
                ("", "must not be blank"),
                ("  ", "must not be blank"),
                (&*"x".repeat(256), "too long"),
            ] {
                let err = api.check_new_folder("ENG", title, None).await.unwrap_err();
                assert!(format!("{err:#}").contains(expected), "{title:?}: {err:#}");
                assert!(
                    format!("{err:#}").contains("Nothing was created"),
                    "{err:#}"
                );
            }
            assert!(requested_paths(&server).await.is_empty());
        }

        #[tokio::test]
        async fn a_folder_parent_in_another_space_or_trashed_is_refused() {
            for (status, space_key, expected) in [
                (
                    "current",
                    "OPS",
                    "a folder is created in its parent's space",
                ),
                ("trashed", "ENG", "a folder can be created only under"),
            ] {
                let server = MockServer::start().await;
                mount_folder_space(&server).await;
                mount_parent(&server, "100", status, 11111, space_key).await;
                let err = folder_api(&server)
                    .check_new_folder("ENG", "Plans", Some("100"))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains(expected), "{err}");
            }
        }

        #[tokio::test]
        async fn a_folder_is_not_created_under_a_blog_post() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            crate::test_support::mount_parent_of_type(
                &server, "100", "blogpost", "current", 11111, "ENG",
            )
            .await;
            let err = folder_api(&server)
                .check_new_folder("ENG", "Plans", Some("100"))
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("Parent 100 is a blog post, which cannot have a folder under it"),
                "{err}"
            );
        }

        #[tokio::test]
        async fn a_folder_parent_id_that_is_not_one_segment_is_refused_before_any_request() {
            let server = MockServer::start().await;
            let err = folder_api(&server)
                .check_new_folder("ENG", "Plans", Some("1/2"))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Invalid parent ID"), "{err}");
            assert!(requested_paths(&server).await.is_empty());
        }

        #[tokio::test]
        async fn a_refused_folder_create_names_the_folder_and_keeps_the_reason() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/folders"))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "errors": [{"status": 400, "title": "A folder exists with the same title in this space"}]
                })))
                .mount(&server)
                .await;
            let new = NewFolder {
                space_key: "ENG".to_string(),
                space_id: "98765".to_string(),
                title: "Plans".to_string(),
                parent_id: None,
            };

            let err = folder_api(&server).create_folder(&new).await.unwrap_err();

            let message = format!("{err:#}");
            assert!(
                message.contains("Failed to create folder \"Plans\" in space ENG"),
                "{message}"
            );
            assert!(
                message.contains("A folder exists with the same title"),
                "{message}"
            );
        }

        #[tokio::test]
        async fn a_folder_is_read_with_its_space_and_ancestors() {
            let server = MockServer::start().await;
            mount_folder(&server, "555", "current").await;

            let folder = folder_api(&server).get_folder("555").await.unwrap();

            assert_eq!(folder.title, "Plans");
            assert_eq!(folder.status, "current");
            assert_eq!(folder.space_key.as_deref(), Some("ENG"));
            assert_eq!(folder.space_id, "98765");
            assert_eq!(
                folder.ancestors,
                [FolderAncestor {
                    id: "100".to_string(),
                    content_type: "page".to_string()
                }]
            );
        }

        #[tokio::test]
        async fn a_folder_without_a_status_is_not_deleted() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "555", "title": "Plans"})),
                )
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .respond_with(ResponseTemplate::new(204))
                .expect(0)
                .mount(&server)
                .await;

            let err = folder_api(&server).delete_folder("555").await.unwrap_err();

            assert!(err.to_string().contains("is unknown"), "{err}");
        }

        #[tokio::test]
        async fn a_trashed_folder_is_read_without_ancestors() {
            let server = MockServer::start().await;
            let mut trashed = folder_json("555", "trashed");
            trashed["parentId"] = serde_json::Value::Null;
            trashed["parentType"] = serde_json::Value::Null;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(200).set_body_json(trashed))
                .mount(&server)
                .await;
            mount_folder_space(&server).await;

            let folder = folder_api(&server).get_folder("555").await.unwrap();

            assert_eq!(folder.status, "trashed");
            assert_eq!(folder.space_key.as_deref(), Some("ENG"));
            assert_eq!(folder.parent_id, None);
            assert!(folder.ancestors.is_empty());
            let paths = requested_paths(&server).await;
            assert!(
                !paths.iter().any(|p| p.ends_with("/ancestors")),
                "{paths:?}"
            );
        }

        #[tokio::test]
        async fn a_folder_without_a_space_id_is_read_without_its_space_key() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "555", "title": "Plans", "status": "trashed"}),
                ))
                .mount(&server)
                .await;

            let folder = folder_api(&server).get_folder("555").await.unwrap();

            assert_eq!(folder.space_key, None);
            assert_eq!(folder.url, None);
            assert_eq!(requested_paths(&server).await.len(), 1);
        }

        #[tokio::test]
        async fn a_new_folder_takes_the_space_key_as_confluence_spells_it() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/spaces"))
                .and(query_param("keys", "eng"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"results": [{"id": "98765", "key": "ENG"}]}),
                    ),
                )
                .mount(&server)
                .await;
            mount_folder_titles(&server, serde_json::json!([])).await;

            let new = folder_api(&server)
                .check_new_folder("eng", "Plans", None)
                .await
                .unwrap();

            assert_eq!(new.space_key, "ENG");
            assert_eq!(new.space_id, "98765");
            // The title is looked up in the space as Confluence spells it.
            assert_eq!(
                folder_title_searches(&server).await,
                [r#"type=folder and space="ENG" and title="Plans""#]
            );
        }

        #[tokio::test]
        async fn a_new_folder_keeps_the_typed_key_when_confluence_gives_none() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/spaces"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
                )
                .mount(&server)
                .await;
            mount_folder_titles(&server, serde_json::json!([])).await;

            let new = folder_api(&server)
                .check_new_folder("ENG", "Plans", None)
                .await
                .unwrap();

            assert_eq!(new.space_key, "ENG");
        }

        #[tokio::test]
        async fn folder_ancestors_past_the_limit_are_read_from_the_topmost() {
            let server = MockServer::start().await;
            // The nearest 250 ancestors: folders 1..=250, folder 1 on top.
            let nearest: Vec<serde_json::Value> = (1..=ANCESTOR_LIMIT)
                .map(|i| serde_json::json!({"id": i.to_string(), "type": "folder"}))
                .collect();
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555/ancestors"))
                .and(query_param("limit", "250"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "results": nearest })),
                )
                .mount(&server)
                .await;
            // Folder 1's own ancestors: the space's home page, with no type.
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/1/ancestors"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": [{"id": "100"}]})),
                )
                .mount(&server)
                .await;

            let ancestors = folder_api(&server)
                .get_container_ancestors("folders", "555")
                .await
                .unwrap();

            assert_eq!(ancestors.len(), ANCESTOR_LIMIT + 1);
            assert_eq!(
                ancestors[0],
                FolderAncestor {
                    id: "100".to_string(),
                    content_type: "page".to_string()
                }
            );
            assert_eq!(ancestors[1].id, "1");
            assert_eq!(ancestors[ANCESTOR_LIMIT].id, "250");
        }

        #[tokio::test]
        async fn folder_ancestors_stop_at_a_full_batch_topped_by_an_unknown_type_or_itself() {
            for top in [
                serde_json::json!({"id": "1", "type": "mystery"}),
                serde_json::json!({"id": "555", "type": "folder"}),
            ] {
                let server = MockServer::start().await;
                let mut nearest = vec![top];
                nearest.extend(
                    (2..=ANCESTOR_LIMIT)
                        .map(|i| serde_json::json!({"id": i.to_string(), "type": "folder"})),
                );
                Mock::given(method("GET"))
                    .and(path("/wiki/api/v2/folders/555/ancestors"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({ "results": nearest })),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;

                let ancestors = folder_api(&server)
                    .get_container_ancestors("folders", "555")
                    .await
                    .unwrap();

                assert_eq!(ancestors.len(), ANCESTOR_LIMIT);
            }
        }

        #[tokio::test]
        async fn a_missing_folder_says_a_page_id_is_not_a_folders() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/12345"))
                .respond_with(ResponseTemplate::new(404).set_body_string("Content not found"))
                .mount(&server)
                .await;

            let err = folder_api(&server).get_folder("12345").await.unwrap_err();

            let message = err.to_string();
            assert!(message.contains("Folder 12345 not found"), "{message}");
            assert!(
                message.contains(
                    "A page's ID is not a folder's: `confluence children` (MCP: \
                     `confluence_children`) gives the type of each item."
                ),
                "{message}"
            );
        }

        #[tokio::test]
        async fn an_invalid_folder_id_is_refused_before_any_request() {
            let server = MockServer::start().await;
            let err = folder_api(&server).get_folder("..").await.unwrap_err();
            assert!(err.to_string().contains("Invalid folder ID"), "{err}");
            assert!(requested_paths(&server).await.is_empty());
        }

        #[tokio::test]
        async fn a_current_folder_is_moved_to_the_trash() {
            let server = MockServer::start().await;
            mount_folder(&server, "555", "current").await;
            Mock::given(method("DELETE"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let folder = folder_api(&server).delete_folder("555").await.unwrap();

            assert_eq!(folder.title, "Plans");
            assert_eq!(folder.parent_id.as_deref(), Some("100"));
            // No purge, or any other query, is sent.
            let deletes: Vec<_> = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == "DELETE")
                .collect();
            assert_eq!(deletes[0].url.query(), None);
        }

        #[tokio::test]
        async fn a_folder_that_is_not_current_is_never_sent_a_delete() {
            for (status, expected) in [
                (
                    "trashed",
                    "already in the trash. jiraiya does not purge folders",
                ),
                ("archived", "is archived: only a current folder"),
            ] {
                let server = MockServer::start().await;
                mount_folder(&server, "555", status).await;
                Mock::given(method("DELETE"))
                    .respond_with(ResponseTemplate::new(204))
                    .expect(0)
                    .mount(&server)
                    .await;

                let err = folder_api(&server).delete_folder("555").await.unwrap_err();

                assert!(err.to_string().contains(expected), "{status}: {err}");
                assert!(err.to_string().contains("(Plans)"), "{err}");
            }
        }

        #[tokio::test]
        async fn a_refused_folder_delete_names_the_folder() {
            let server = MockServer::start().await;
            mount_folder(&server, "555", "current").await;
            Mock::given(method("DELETE"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(403).set_body_string("Not permitted"))
                .mount(&server)
                .await;

            let err = folder_api(&server).delete_folder("555").await.unwrap_err();

            let message = format!("{err:#}");
            assert!(message.contains("Failed to delete folder 555"), "{message}");
            assert!(message.contains("403"), "{message}");
        }

        /// Mounts the v1 read of folder 555 in space ENG, as a page create or
        /// move reads its parent or target.
        async fn mount_v1_folder(server: &MockServer) {
            Mock::given(method("GET"))
                .and(path("/wiki/rest/api/content/555"))
                .and(query_param("status", "any"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "555", "type": "folder", "status": "current",
                    "space": {"id": 98765, "key": "ENG"}
                })))
                .mount(server)
                .await;
        }

        #[tokio::test]
        async fn a_folder_is_a_page_creates_parent() {
            let server = MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            mount_v1_folder(&server).await;

            let check = folder_api(&server)
                .check_new_content(
                    ConfluenceContentType::Page,
                    "ENG",
                    "Notes",
                    Some("555"),
                    PageStatus::Current,
                )
                .await
                .unwrap();

            assert_eq!(check.space_id, "98765");
        }

        #[tokio::test]
        async fn a_page_moves_into_a_folder() {
            let server = MockServer::start().await;
            mount_v1_folder(&server).await;
            mount_content_space(&server, "12345", "ENG", None).await;
            Mock::given(method("PUT"))
                .and(path("/wiki/rest/api/content/12345/move/append/555"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"pageId": "12345"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            mount_ancestor_fetch(&server, "12345", "555").await;

            let moved = folder_api(&server)
                .move_page(
                    "12345",
                    "555",
                    MovePosition::Append,
                    CrossSpaceMove::Refuse(None),
                )
                .await
                .unwrap();

            assert_eq!(moved.parent_id.as_deref(), Some("555"));
        }

        /// A folder of the space holding a title, as the CQL search lists it.
        fn title_holder(id: &str, title: &str, status: &str) -> serde_json::Value {
            serde_json::json!({"id": id, "type": "folder", "title": title, "status": status})
        }

        #[tokio::test]
        async fn a_new_folder_whose_title_another_folder_holds_is_refused() {
            for title in ["plans", " PLANS ", "Plans"] {
                let server = MockServer::start().await;
                mount_folder_space(&server).await;
                mount_folder_titles(
                    &server,
                    serde_json::json!([title_holder("777", "Plans", "current")]),
                )
                .await;

                let err = folder_api(&server)
                    .check_new_folder("ENG", title, None)
                    .await
                    .unwrap_err();

                assert_eq!(
                    err.to_string(),
                    format!(
                        "Folder title {title:?} is taken in space ENG: folder 777 is titled \
                         \"Plans\", and Confluence allows one folder per title in a space, \
                         ignoring case. Choose another title. Nothing was created."
                    )
                );
                assert_eq!(
                    folder_title_searches(&server).await,
                    [r#"type=folder and space="ENG" and title="Plans""#
                        .replace("Plans", title.trim())]
                );
            }
        }

        #[tokio::test]
        async fn only_a_current_folder_with_the_same_title_holds_it() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            // A trashed folder, and a title CQL matched more loosely.
            mount_folder_titles(
                &server,
                serde_json::json!([
                    title_holder("777", "Plans", "trashed"),
                    title_holder("778", "Plans 2026", "current"),
                ]),
            )
            .await;

            let new = folder_api(&server)
                .check_new_folder("ENG", "Plans", None)
                .await
                .unwrap();

            assert_eq!(new.title, "Plans");
        }

        #[tokio::test]
        async fn a_folder_the_search_index_still_lists_holds_no_title_once_gone() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            // The index still lists both as current: 777 has since been
            // trashed, and 778 purged.
            mount_folder_titles(
                &server,
                serde_json::json!([
                    title_holder("777", "Plans", "current"),
                    title_holder("778", "Plans", "current"),
                ]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/777"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(folder_json("777", "trashed")),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/778"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;

            let new = folder_api(&server)
                .check_new_folder("ENG", "Plans", None)
                .await
                .unwrap();

            assert_eq!(new.title, "Plans");
            let paths = requested_paths(&server).await;
            for read in ["/wiki/api/v2/folders/777", "/wiki/api/v2/folders/778"] {
                assert!(paths.iter().any(|p| p == read), "{paths:?}");
            }
        }

        #[tokio::test]
        async fn a_failed_read_of_a_folder_found_fails_the_check() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            mount_folder_titles(
                &server,
                serde_json::json!([title_holder("777", "Plans", "current")]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/777"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;

            let err = folder_api(&server)
                .check_new_folder("ENG", "Plans", None)
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains("500"), "{err:#}");
        }

        #[tokio::test]
        async fn a_trashed_folder_is_restored_with_a_v1_update() {
            let server = MockServer::start().await;
            crate::test_support::mount_folder_restore(&server, "555", 2).await;
            let api = folder_api(&server);

            let restore = api.plan_folder_restore("555").await.unwrap();
            assert_eq!(restore.path(), "/wiki/rest/api/content/555");
            let folder = api.restore_folder("555").await.unwrap();

            assert_eq!(folder.status, "current");
            assert_eq!(folder.location(), "page 200");
            assert_eq!(
                crate::test_support::put_bodies(&server).await,
                [serde_json::json!({
                    "id": "555",
                    "type": "folder",
                    "status": "current",
                    "title": "Plans",
                    "version": {"number": 4},
                })]
            );
            // The title is checked before each send, in the folder's space.
            assert_eq!(
                folder_title_searches(&server).await,
                [r#"type=folder and space="ENG" and title="Plans""#; 2]
            );
        }

        #[tokio::test]
        async fn a_folder_that_is_not_trashed_is_never_sent_a_restore() {
            for status in [Some("current"), Some("archived"), None] {
                let server = MockServer::start().await;
                let mut folder = folder_json("555", status.unwrap_or("current"));
                if status.is_none() {
                    folder.as_object_mut().unwrap().remove("status");
                }
                Mock::given(method("GET"))
                    .and(path("/wiki/api/v2/folders/555"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(folder))
                    .mount(&server)
                    .await;

                let err = folder_api(&server).restore_folder("555").await.unwrap_err();

                let shown = status.unwrap_or("unknown");
                assert_eq!(
                    err.to_string(),
                    format!(
                        "Folder 555 (Plans) is {shown}, not in the trash: only a trashed folder \
                         can be restored from it"
                    )
                );
                assert_eq!(requested_paths(&server).await.len(), 1, "{shown}");
            }
        }

        #[tokio::test]
        async fn a_folder_whose_title_is_taken_is_not_restored() {
            let server = MockServer::start().await;
            crate::test_support::mount_folder_restore(&server, "555", 1).await;
            // The folder itself is listed too, and does not count.
            mount_folder_titles(
                &server,
                serde_json::json!([
                    title_holder("555", "Plans", "current"),
                    title_holder("777", "PLANS", "current"),
                ]),
            )
            .await;

            let err = folder_api(&server).restore_folder("555").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                "Folder 555 was not restored from the trash: its title \"Plans\" is taken in \
                 space ENG: folder 777 is titled \"PLANS\", and Confluence allows one folder \
                 per title in a space, ignoring case. Confluence would restore it regardless, \
                 leaving two folders with that title. Rename that folder in Confluence, or move \
                 it to the trash, first"
            );
            assert!(crate::test_support::put_bodies(&server).await.is_empty());
        }

        /// Mocks the read of folder `id`, `status` and titled `title`.
        async fn mount_folder_read(server: &MockServer, id: &str, title: &str, status: &str) {
            let mut folder = folder_json(id, status);
            folder["title"] = serde_json::json!(title);
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/folders/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(folder))
                .mount(server)
                .await;
        }

        #[tokio::test]
        async fn a_folder_too_new_for_the_search_is_found_under_the_home_page() {
            // The search lists nothing (rust-works/jiraiya#699).
            let server = MockServer::start().await;
            crate::test_support::mount_folder_restore(&server, "555", 1).await;
            // The listing need not say the status of what it lists.
            crate::test_support::mount_home_page(
                &server,
                serde_json::json!([{"id": "777", "type": "folder", "title": " PLANS "}]),
            )
            .await;
            mount_folder_read(&server, "777", " PLANS ", "current").await;

            let err = folder_api(&server).restore_folder("555").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                "Folder 555 was not restored from the trash: its title \"Plans\" is taken in \
                 space ENG: folder 777 is titled \" PLANS \", and Confluence allows one folder \
                 per title in a space, ignoring case. Confluence would restore it regardless, \
                 leaving two folders with that title. Rename that folder in Confluence, or move \
                 it to the trash, first"
            );
            assert!(crate::test_support::put_bodies(&server).await.is_empty());
        }

        #[tokio::test]
        async fn only_another_current_folder_of_that_title_under_the_home_page_holds_it() {
            let server = MockServer::start().await;
            crate::test_support::mount_folder_restore(&server, "555", 1).await;
            crate::test_support::mount_home_page(
                &server,
                serde_json::json!([
                    {"id": "10", "type": "page", "title": "Plans", "status": "current"},
                    title_holder("11", "Plans", "draft"),
                    title_holder("12", "Plans 2", "current"),
                    // The folder being restored.
                    title_holder("555", "Plans", "current"),
                    // Trashed since it was listed.
                    title_holder("777", "Plans", "current"),
                ]),
            )
            .await;
            mount_folder_read(&server, "777", "Plans", "trashed").await;

            folder_api(&server).restore_folder("555").await.unwrap();

            assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
            let read = requested_paths(&server).await;
            for id in ["10", "11", "12"] {
                assert!(
                    !read.contains(&format!("/wiki/api/v2/folders/{id}")),
                    "{read:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_refused_home_page_listing_names_no_holder_but_a_failed_one_stops() {
            for (status, restored) in [(401, true), (403, true), (404, true), (500, false)] {
                let server = MockServer::start().await;
                crate::test_support::mount_folder_restore(&server, "555", 1).await;
                crate::test_support::mount_home_page(&server, serde_json::json!([])).await;
                Mock::given(method("GET"))
                    .and(path(crate::test_support::HOME_PAGE_CHILDREN))
                    .respond_with(ResponseTemplate::new(status))
                    .with_priority(1)
                    .mount(&server)
                    .await;

                let result = folder_api(&server).restore_folder("555").await;

                assert_eq!(result.is_ok(), restored, "{status}: {result:?}");
                assert_eq!(
                    crate::test_support::put_bodies(&server).await.len(),
                    usize::from(restored),
                    "{status}"
                );
            }
        }

        #[test]
        fn a_refused_home_page_listing_is_logged() {
            let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let server = MockServer::start().await;
                    crate::test_support::mount_folder_restore(&server, "555", 1).await;
                    // The listing of the home page's children is refused.
                    crate::test_support::mount_home_page(&server, serde_json::json!([])).await;
                    Mock::given(method("GET"))
                        .and(path(crate::test_support::HOME_PAGE_CHILDREN))
                        .respond_with(ResponseTemplate::new(403))
                        .with_priority(1)
                        .mount(&server)
                        .await;
                    folder_api(&server).restore_folder("555").await.unwrap();
                });
            });

            assert!(
                logs.contains("The folders under page 200 were not listed"),
                "{logs}"
            );
        }

        #[tokio::test]
        async fn a_folder_without_a_version_or_title_is_restored_unchecked_at_version_two() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            crate::test_support::mount_home_page(&server, serde_json::json!([])).await;
            let mut folder = crate::test_support::trashed_folder_json("555");
            folder["title"] = serde_json::json!("");
            folder.as_object_mut().unwrap().remove("version");
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(200).set_body_json(folder))
                .mount(&server)
                .await;

            let restore = folder_api(&server)
                .plan_folder_restore("555")
                .await
                .unwrap();

            assert_eq!(restore.body()["version"]["number"], 2);
            assert!(folder_title_searches(&server).await.is_empty());
            assert!(!requested_paths(&server)
                .await
                .contains(&crate::test_support::HOME_PAGE_CHILDREN.to_string()));
        }

        #[tokio::test]
        async fn a_refused_folder_restore_names_the_folder() {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(crate::test_support::trashed_folder_json("555")),
                )
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path("/wiki/rest/api/content/555"))
                .respond_with(ResponseTemplate::new(403).set_body_string("Not permitted"))
                .mount(&server)
                .await;

            let err = folder_api(&server).restore_folder("555").await.unwrap_err();

            let message = format!("{err:#}");
            assert!(
                message.contains("Failed to restore folder 555 from the trash"),
                "{message}"
            );
            assert!(message.contains("403"), "{message}");
        }

        #[tokio::test]
        async fn a_restored_folder_that_cannot_be_read_back_says_it_was_restored() {
            let server = MockServer::start().await;
            crate::test_support::mount_folder_restore(&server, "555", 1).await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/555"))
                .respond_with(ResponseTemplate::new(500))
                .with_priority(2)
                .mount(&server)
                .await;

            let err = folder_api(&server).restore_folder("555").await.unwrap_err();

            assert!(
                err.to_string()
                    .contains("Folder 555 was restored from the trash, but could not be read back"),
                "{err:#}"
            );
            assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
        }

        #[test]
        fn a_new_folders_body_names_its_parent_only_when_it_has_one() {
            let mut new = NewFolder {
                space_key: "ENG".to_string(),
                space_id: "98765".to_string(),
                title: "Plans".to_string(),
                parent_id: Some("100".to_string()),
            };
            assert_eq!(
                new.body(),
                serde_json::json!({"spaceId": "98765", "title": "Plans", "parentId": "100"})
            );
            new.parent_id = None;
            assert_eq!(
                new.body(),
                serde_json::json!({"spaceId": "98765", "title": "Plans"})
            );
        }
    }

    /// A copy destination under parent page `id`.
    fn parent(id: &str) -> CopyDestination {
        CopyDestination::ParentPage(id.to_string())
    }

    #[tokio::test]
    async fn copy_page_to_a_space_sends_the_items_chosen() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "destination": {"type": "space", "value": "ENG"},
                "pageTitle": "Top",
                "copyAttachments": false,
                "copyPermissions": true,
                "copyProperties": false,
                "copyLabels": true,
                "copyCustomContents": false
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99999", "title": "Top"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let options = CopyOptions::from_items(&[CopyItem::Labels, CopyItem::Permissions]);
        let copy = api
            .copy_page(
                "12345",
                &CopyDestination::Space("ENG".to_string()),
                "Top",
                options,
            )
            .await
            .unwrap();
        assert_eq!(copy.id, "99999");
    }

    /// Mounts a hierarchy copy of page 12345 that expects `body` and starts
    /// task 777.
    async fn mount_hierarchy_copy(server: &wiremock::MockServer, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/pagehierarchy/copy",
            ))
            .and(wiremock::matchers::body_json(body))
            .respond_with(wiremock::ResponseTemplate::new(202).set_body_json(
                serde_json::json!({"id": "777", "links": {"status": "/rest/api/longtask/777"}}),
            ))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn copy_page_hierarchy_sends_the_title_options_and_returns_the_task() {
        let cases = [
            (TitleOptions::default(), None),
            (
                TitleOptions {
                    prefix: Some("Copy - ".to_string()),
                    replace: None,
                },
                Some(serde_json::json!({"prefix": "Copy - "})),
            ),
            (
                TitleOptions {
                    prefix: None,
                    replace: Some(("2025".to_string(), String::new())),
                },
                Some(serde_json::json!({"search": "2025", "replace": ""})),
            ),
            (
                TitleOptions {
                    prefix: Some("New ".to_string()),
                    replace: Some(("Draft".to_string(), "Final".to_string())),
                },
                Some(serde_json::json!({"prefix": "New ", "search": "Draft", "replace": "Final"})),
            ),
        ];
        for (titles, title_options) in cases {
            let (server, api) = mock_api().await;
            let mut body = serde_json::json!({
                "destinationPageId": "456",
                "copyAttachments": true,
                "copyPermissions": false,
                "copyProperties": true,
                "copyLabels": true,
                "copyCustomContents": false
            });
            if let Some(options) = title_options {
                body["titleOptions"] = options;
            }
            mount_hierarchy_copy(&server, body).await;

            let task = api
                .copy_page_hierarchy("12345", "456", CopyOptions::default(), &titles)
                .await
                .unwrap();
            assert_eq!(task, "777");
        }
    }

    #[tokio::test]
    async fn copy_page_hierarchy_refuses_blank_title_options_without_a_request() {
        let (server, api) = mock_api().await;
        let blank_prefix = TitleOptions {
            prefix: Some("  ".to_string()),
            replace: None,
        };
        let empty_search = TitleOptions {
            prefix: None,
            replace: Some((String::new(), "x".to_string())),
        };
        for (titles, expected) in [(blank_prefix, "prefix"), (empty_search, "replace")] {
            let error = api
                .copy_page_hierarchy("12345", "456", CopyOptions::default(), &titles)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(error.to_string().contains("Nothing was copied"), "{error}");
        }
        let error = api
            .copy_page_hierarchy(
                "12345",
                "",
                CopyOptions::default(),
                &TitleOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("destination page ID"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn copy_page_hierarchy_reports_confluence_refusal() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string(
                "The copied content tree has conflicting titles. Please specify a title \
                 prefix to avoid conflict.",
            ))
            .mount(&server)
            .await;
        let error = api
            .copy_page_hierarchy(
                "12345",
                "456",
                CopyOptions::default(),
                &TitleOptions::default(),
            )
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("400"), "{message}");
        assert!(message.contains("conflicting titles"), "{message}");
    }

    /// The body of a finished, successful hierarchy copy task, as Confluence
    /// sends it.
    fn copied_task_json() -> serde_json::Value {
        serde_json::json!({
            "id": "777",
            "name": {"key": "BulkPageCopyTaskRunner", "args": []},
            "elapsedTime": 610,
            "percentageComplete": 100,
            "successful": true,
            "finished": true,
            "messages": [{"translation": "copied", "args": []}],
            "status": "STATUS_COPIED_PAGES",
            "errors": [],
            "additionalDetails": {"destinationId": "900", "totalPageNeedToCopy": 3}
        })
    }

    #[tokio::test]
    async fn get_long_task_reads_the_copy_details() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(copied_task_json()))
            .expect(1)
            .mount(&server)
            .await;

        let task = api.get_long_task("777").await.unwrap();
        assert_eq!(
            task,
            ConfluenceLongTask {
                id: "777".to_string(),
                name: Some("BulkPageCopyTaskRunner".to_string()),
                status: Some("STATUS_COPIED_PAGES".to_string()),
                finished: true,
                successful: true,
                percentage_complete: 100,
                elapsed_ms: Some(610),
                destination_id: Some("900".to_string()),
                pages_to_copy: Some(3),
                messages: vec!["copied".to_string()],
                errors: vec![],
            }
        );
        assert_eq!(task.failure(), None);
    }

    #[tokio::test]
    async fn get_long_task_reads_odd_field_types_leniently() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "finished": true,
                    "successful": true,
                    "percentageComplete": -1,
                    "elapsedTime": "12",
                    "additionalDetails": {"destinationId": 900, "totalPageNeedToCopy": "3"}
                })),
            )
            .mount(&server)
            .await;
        let task = api.get_long_task("777").await.unwrap();
        assert_eq!(task.percentage_complete, 0);
        assert_eq!(task.elapsed_ms, Some(12));
        assert_eq!(task.destination_id.as_deref(), Some("900"));
        assert_eq!(task.pages_to_copy, Some(3));

        server.reset().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "percentageComplete": 250,
                    "additionalDetails": {"destinationId": null, "totalPageNeedToCopy": -2}
                })),
            )
            .mount(&server)
            .await;
        let task = api.get_long_task("777").await.unwrap();
        assert_eq!(task.percentage_complete, 100);
        assert_eq!(task.destination_id, None);
        assert_eq!(task.pages_to_copy, None);
    }

    #[tokio::test]
    async fn get_long_task_reports_a_missing_task_and_refuses_a_bad_id() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("No task found"))
            .mount(&server)
            .await;
        let error = api.get_long_task("1").await.unwrap_err();
        assert!(format!("{error:#}").contains("404"), "{error:#}");
        let error = api.get_long_task("../x").await.unwrap_err();
        assert!(error.to_string().contains("task ID"), "{error}");
    }

    #[tokio::test]
    async fn wait_for_long_task_polls_until_finished() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "percentageComplete": 40, "finished": false}),
            ))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(copied_task_json()))
            .mount(&server)
            .await;

        let task = api
            .wait_for_long_task(
                "777",
                std::time::Duration::from_millis(1),
                LONG_TASK_WAIT_TIMEOUT,
            )
            .await
            .unwrap();
        assert!(task.finished);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn copy_page_refuses_a_blank_destination_without_a_request() {
        let (server, api) = mock_api().await;
        for (destination, expected) in [
            (parent(""), "destination page ID"),
            (CopyDestination::Space(" ".to_string()), "space key"),
        ] {
            let error = api
                .copy_page("12345", &destination, "T", CopyOptions::default())
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{message}");
            assert!(message.contains("Nothing was copied"), "{message}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn wait_for_long_task_names_the_task_when_a_read_fails() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let error = api
            .wait_for_long_task(
                "777",
                std::time::Duration::from_millis(1),
                LONG_TASK_WAIT_TIMEOUT,
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Failed to read Confluence task 777");
        assert!(format!("{error:#}").contains("502"), "{error:#}");
    }

    #[tokio::test]
    async fn wait_for_long_task_gives_up_after_the_timeout() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "percentageComplete": 40, "finished": false}),
            ))
            .mount(&server)
            .await;

        let error = api
            .wait_for_long_task(
                "777",
                std::time::Duration::from_millis(1),
                std::time::Duration::ZERO,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Confluence task 777 has not finished after 0 s (40%)"
        );
    }

    // ── children_move ───────────────────────────────────────────────

    #[test]
    fn a_trashed_pages_children_move_up_to_its_parent_or_the_top_of_the_space() {
        use ContentRemoval::{Discard, Purge, Trash, TrashThenPurge};
        let api = ConfluenceApi::new(
            AtlassianClient::new("https://example.atlassian.net", "u@t.com", "tok").unwrap(),
        );
        let page = ConfluenceContentType::Page;
        let parent = ContentParent {
            id: "456".to_string(),
            content_type: Some("folder".to_string()),
        };
        let to = |removal, parent| api.children_move(page, removal, parent);
        let moved = to(Trash, Some(&parent)).unwrap();
        assert_eq!(
            moved.when_asked(),
            "Any pages and folders under it are not deleted: they move up to folder 456, and a \
             restore does not move them back."
        );
        assert_eq!(
            moved.in_a_dry_run(),
            "Any pages and folders under it would move up to folder 456, not be deleted, and a \
             restore would not move them back."
        );
        // The restore is not one for a page that is purged.
        let purged = to(TrashThenPurge, None).unwrap();
        assert_eq!(
            purged.when_asked(),
            "Any pages and folders under it are not deleted: they move up to the top level of \
             the space."
        );
        assert_eq!(
            purged.in_a_dry_run(),
            "Any pages and folders under it would move up to the top level of the space, not be \
             deleted."
        );
        // Nothing is said of a page already in the trash, or of a draft.
        assert_eq!(to(Purge, Some(&parent)), None);
        assert_eq!(to(Discard, Some(&parent)), None);
        // A blog post holds nothing.
        assert_eq!(
            api.children_move(ConfluenceContentType::BlogPost, Trash, Some(&parent)),
            None
        );
        // Server and Data Center do not read the parent.
        let pat = ConfluenceApi::new(crate::test_support::pat_client("https://host.example.com"));
        assert_eq!(pat.children_move(page, Trash, None), None);
    }

    // ── hint_content_type ───────────────────────────────────────────

    /// A failed request answered `status` with `body`.
    fn failure(status: u16, body: &str) -> Result<()> {
        Err(AtlassianError::ApiRequestFailed {
            status,
            body: body.to_string(),
        })
        .context("Failed to fetch Confluence content")
    }

    const NOT_FOUND_404: &str = r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Cannot find a page with id [777]","detail":null}]}"#;
    const INVALID_400: &str = r#"{"errors":[{"status":400,"title":"Invalid input"}]}"#;

    /// Mounts the answer to the probe for `content_type` content 777.
    async fn mount_probe(
        server: &wiremock::MockServer,
        content_type: ConfluenceContentType,
        status: u16,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{}/777",
                content_type.collection()
            )))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(
                serde_json::json!({"id": "777", "status": "current", "title": "Content"}),
            ))
            .mount(server)
            .await;
    }

    /// Every hint, with the request and the content type it is for.
    const HINTS: [ContentTypeHint; 20] = [
        BLOG_FLAG_CLI,
        BLOG_FLAG_MCP,
        READ_CLI,
        WRITE_CLI,
        READ_MCP,
        READ_TO_FILE_MCP,
        WRITE_MCP,
        EDIT_CLI,
        DELETE_CLI,
        PUBLISH_CLI,
        RESTORE_CLI,
        DELETE_MCP,
        PUBLISH_MCP,
        RESTORE_MCP,
        PATCH_CLI,
        PATCH_MCP,
        DOWNLOAD_CLI,
        DOWNLOAD_MCP,
        ATTACHMENTS_CLI,
        ATTACHMENTS_MCP,
    ];

    #[tokio::test]
    async fn the_other_content_types_id_names_the_callers_advice() {
        let page = ConfluenceContentType::Page;
        let blog = ConfluenceContentType::BlogPost;
        for (asked, found, expected) in [
            (page, blog, "777 is a blog post, not a page: "),
            (blog, page, "777 is a page, not a blog post: "),
        ] {
            for (status, body) in [(404, NOT_FOUND_404), (400, INVALID_400)] {
                for hint in HINTS {
                    let (server, api) = mock_api().await;
                    mount_probe(&server, found, 200).await;
                    let error = api
                        .hint_content_type(failure(status, body), asked, "777", hint)
                        .await
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!("{expected}{}", hint.advice(found))
                    );
                    // The request's own failure is kept beneath the hint.
                    let full = format!("{error:#}");
                    assert!(full.contains(&format!("HTTP {status}")), "{full}");
                    assert!(error.downcast_ref::<AtlassianError>().is_some());
                    assert_eq!(
                        requested(&server).await,
                        [format!("GET /wiki/api/v2/{}/777", found.collection())]
                    );
                }
            }
        }
    }

    #[test]
    fn each_hint_gives_its_callers_spelling() {
        let advice: Vec<_> = HINTS.iter().map(|h| (h.blog_post, h.page)).collect();
        assert_eq!(
            advice,
            [
                ("pass `--blog` for a blog post", "drop `--blog` for a page"),
                (
                    "pass `blog: true` for a blog post",
                    "drop `blog: true` for a page"
                ),
                (
                    "use `confluence blog read` for a blog post",
                    "use `confluence read` for a page"
                ),
                (
                    "use `confluence blog write` for a blog post",
                    "use `confluence write` for a page"
                ),
                (
                    "use `confluence_blog_read` for a blog post",
                    "use `confluence_read` for a page"
                ),
                (
                    "use `confluence_blog_read_to_file` for a blog post",
                    "use `confluence_read_to_file` for a page"
                ),
                (
                    "use `confluence_blog_write` for a blog post",
                    "use `confluence_write` for a page"
                ),
                (
                    "use `confluence blog edit` for a blog post",
                    "use `confluence edit` for a page"
                ),
                (
                    "use `confluence blog delete` for a blog post",
                    "use `confluence delete` for a page"
                ),
                (
                    "use `confluence blog publish` for a blog post",
                    "use `confluence publish` for a page"
                ),
                (
                    "use `confluence blog restore` for a blog post",
                    "use `confluence restore` for a page"
                ),
                (
                    "use `confluence_blog_delete` for a blog post",
                    "use `confluence_delete` for a page"
                ),
                (
                    "use `confluence_blog_publish` for a blog post",
                    "use `confluence_publish` for a page"
                ),
                (
                    "use `confluence_blog_restore` for a blog post",
                    "use `confluence_restore` for a page"
                ),
                (
                    "use `confluence blog patch` for a blog post",
                    "use `confluence patch` for a page"
                ),
                (
                    "use `confluence_blog_patch` for a blog post",
                    "use `confluence_patch` for a page"
                ),
                ("pass `--blog` for a blog post", "drop `--blog` for a page"),
                (
                    "pass `blog: true` for a blog post",
                    "drop `blog: true` for a page"
                ),
                ("pass `--blog` for a blog post", "drop `--blog` for a page"),
                (
                    "pass `blog: true` for a blog post",
                    "drop `blog: true` for a page"
                ),
            ]
        );
    }

    #[test]
    fn each_hint_names_its_callers_folder_command() {
        let advice: Vec<_> = HINTS.iter().map(|h| h.folder).collect();
        assert_eq!(
            advice,
            [
                "use `confluence folder get` or `confluence children` for a folder",
                "use `confluence_folder_get` or `confluence_children` for a folder",
                "use `confluence folder get` for a folder, or `confluence children` to list \
                 what it holds",
                "a folder has no body (`confluence folder get` shows it)",
                "use `confluence_folder_get` for a folder, or `confluence_children` to list \
                 what it holds",
                "use `confluence_folder_get` for a folder, or `confluence_children` to list \
                 what it holds",
                "a folder has no body (`confluence_folder_get` shows it)",
                "a folder has no body (`confluence folder get` shows it)",
                "use `confluence folder delete` for a folder, which only moves it to the \
                 trash",
                "a folder has no draft to publish (`confluence folder get` shows it)",
                "`confluence folder restore` brings a folder back from the trash, and a \
                 folder has no earlier version to restore",
                "use `confluence_folder_delete` for a folder, which only moves it to the \
                 trash",
                "a folder has no draft to publish (`confluence_folder_get` shows it)",
                "`confluence_folder_restore` brings a folder back from the trash, and a \
                 folder has no earlier version to restore",
                "a folder has no body (`confluence folder get` shows it)",
                "a folder has no body (`confluence_folder_get` shows it)",
                "only a current folder is downloaded, and without `--blog`",
                "only a current folder is downloaded, and without `blog: true`",
                "a folder holds no attachments (`confluence folder get` shows it)",
                "a folder holds no attachments (`confluence_folder_get` shows it)",
            ]
        );
    }

    #[test]
    fn each_hint_spells_the_rest_of_its_advice_as_its_caller_does() {
        for hint in HINTS {
            // MCP spells a tool with underscores, and its flag with a colon.
            let mcp = hint.folder.contains("confluence_") || hint.folder.contains("blog: true");
            let callers = if mcp { OTHER_MCP } else { OTHER_CLI };
            assert_eq!(hint.other.attachment, callers.attachment, "{hint:?}");
            assert_eq!(hint.other.comment, callers.comment, "{hint:?}");
            if hint != DOWNLOAD_CLI && hint != DOWNLOAD_MCP {
                assert_eq!(hint.other.unreadable, callers.unreadable, "{hint:?}");
            }
        }
        assert_eq!(
            [DOWNLOAD_CLI.other.unreadable, DOWNLOAD_MCP.other.unreadable],
            [
                "only a current one is downloaded, and without `--blog`",
                "only a current one is downloaded, and without `blog: true`",
            ]
        );
    }

    // ── published reads before v1 content (rust-works/jiraiya#759) ───

    /// Mounts `response` for `GET path`.
    async fn mount_answer(
        server: &wiremock::MockServer,
        path: &str,
        response: wiremock::ResponseTemplate,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// A v2 read of content in `status` in space `space_id`.
    fn v2_content(status: &str, space_id: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "11111", "status": status, "spaceId": space_id
        }))
    }

    /// A v1 read of content of `content_type` in space `key` (ID `98765`).
    fn v1_content(content_type: &str, key: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "type": content_type, "status": "current", "space": {"id": 98765, "key": key}
        }))
    }

    const PARENT_AS_PAGE: &str = "GET /wiki/api/v2/pages/11111";
    const PARENT_AS_FOLDER: &str = "GET /wiki/api/v2/folders/11111";
    const PARENT_FROM_V1: &str = "GET /wiki/rest/api/content/11111?expand=space&status=any";

    /// Checks a new page in `ENG` (ID `98765`) under `parent`, and returns the
    /// result with the requests that read the parent.
    async fn check_under(
        server: &wiremock::MockServer,
        api: &ConfluenceApi,
        parent: &str,
    ) -> (Result<NewContentCheck>, Vec<String>) {
        crate::test_support::mount_title_lookup(server, "98765", serde_json::json!([])).await;
        let result = api
            .check_new_content(
                ConfluenceContentType::Page,
                "ENG",
                "Child",
                Some(parent),
                PageStatus::Current,
            )
            .await;
        let read = requested(server)
            .await
            .into_iter()
            .filter(|request| request.contains(parent))
            .collect();
        (result, read)
    }

    #[tokio::test]
    async fn a_page_or_folder_parent_is_read_through_v2_alone() {
        for (found, reads) in [
            ("/wiki/api/v2/pages/11111", &[PARENT_AS_PAGE][..]),
            (
                "/wiki/api/v2/folders/11111",
                &[PARENT_AS_PAGE, PARENT_AS_FOLDER],
            ),
        ] {
            let (server, api) = mock_api().await;
            // A draft can be a parent, and the space ID is enough to place it.
            mount_answer(&server, found, v2_content("draft", "98765")).await;

            let (result, read) = check_under(&server, &api, "11111").await;

            result.unwrap();
            assert_eq!(read, reads);
            assert!(requested(&server)
                .await
                .iter()
                .all(|request| !request.contains("/spaces/98765?")
                    && !request.ends_with("/spaces/98765")));
        }
    }

    #[tokio::test]
    async fn a_parent_v2_does_not_answer_with_is_read_through_v1() {
        let not_found = || wiremock::ResponseTemplate::new(404);
        for (page, reads) in [
            // Neither a page nor a folder.
            (
                not_found(),
                &[PARENT_AS_PAGE, PARENT_AS_FOLDER, PARENT_FROM_V1][..],
            ),
            // Refused, as for a login without the scope, or failing: no other
            // collection is asked.
            (
                wiremock::ResponseTemplate::new(401),
                &[PARENT_AS_PAGE, PARENT_FROM_V1],
            ),
            (
                wiremock::ResponseTemplate::new(403),
                &[PARENT_AS_PAGE, PARENT_FROM_V1],
            ),
            (
                wiremock::ResponseTemplate::new(400),
                &[PARENT_AS_PAGE, PARENT_FROM_V1],
            ),
            // An answer that does not say what is needed.
            (
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "11111"})),
                &[PARENT_AS_PAGE, PARENT_FROM_V1],
            ),
        ] {
            let (server, api) = mock_api().await;
            mount_answer(&server, "/wiki/api/v2/pages/11111", page).await;
            mount_answer(
                &server,
                "/wiki/rest/api/content/11111",
                v1_content("whiteboard", "ENG"),
            )
            .await;

            let (result, read) = check_under(&server, &api, "11111").await;

            result.unwrap();
            assert_eq!(read, reads);
        }
    }

    #[tokio::test]
    async fn a_parent_id_that_is_not_a_number_is_not_asked_of_v2() {
        let (server, api) = mock_api().await;
        mount_answer(
            &server,
            "/wiki/rest/api/content/att11111",
            v1_content("attachment", "ENG"),
        )
        .await;

        let (result, read) = check_under(&server, &api, "att11111").await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("is an attachment"), "{error}");
        assert_eq!(
            read,
            ["GET /wiki/rest/api/content/att11111?expand=space&status=any"]
        );
    }

    #[tokio::test]
    async fn a_parent_in_another_space_whose_key_v2_does_not_give_is_read_through_v1() {
        let (server, api) = mock_api().await;
        mount_answer(
            &server,
            "/wiki/api/v2/pages/11111",
            v2_content("current", "4242"),
        )
        .await;
        mount_answer(
            &server,
            "/wiki/api/v2/spaces/4242",
            wiremock::ResponseTemplate::new(403),
        )
        .await;
        mount_answer(
            &server,
            "/wiki/rest/api/content/11111",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "type": "page", "status": "current", "space": {"id": 4242, "key": "OPS"}
            })),
        )
        .await;

        let (result, read) = check_under(&server, &api, "11111").await;

        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Parent 11111 is in space OPS, not ENG"),
            "{error}"
        );
        assert_eq!(read, [PARENT_AS_PAGE, PARENT_FROM_V1]);
    }

    /// Mounts page `id` and its space, as v2 reads them.
    async fn mount_v2_page_in(server: &wiremock::MockServer, id: &str, space_id: &str, key: &str) {
        mount_answer(
            server,
            &format!("/wiki/api/v2/pages/{id}"),
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "title": "Moved Page", "status": "current",
                "spaceId": space_id, "parentId": "456"
            })),
        )
        .await;
        mount_answer(
            server,
            &format!("/wiki/api/v2/spaces/{space_id}"),
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": space_id, "key": key})),
        )
        .await;
    }

    #[tokio::test]
    async fn a_page_move_reads_no_v1_content() {
        let (server, api) = mock_api().await;
        mount_v2_page_in(&server, "12345", "1", "ENG").await;
        mount_v2_page_in(&server, "456", "1", "ENG").await;
        mount_move(&server, 1).await;
        mount_ancestors(&server, "12345", &["10", "456"]).await;

        let moved = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap();

        assert_eq!(moved.space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.title.as_deref(), Some("Moved Page"));
        assert_eq!(moved.warning, None);
        assert!(requested(&server)
            .await
            .iter()
            .all(|request| !request.starts_with("GET /wiki/rest/")));
    }

    #[tokio::test]
    async fn a_move_into_another_space_is_refused_from_the_v2_reads() {
        let (server, api) = mock_api().await;
        mount_v2_page_in(&server, "12345", "1", "ENG").await;
        mount_v2_page_in(&server, "456", "2", "OPS").await;
        mount_move(&server, 0).await;

        let error = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("from space ENG to space OPS"), "{error}");
    }

    #[tokio::test]
    async fn a_move_whose_space_key_v2_does_not_give_reads_v1() {
        let (server, api) = mock_api().await;
        mount_answer(
            &server,
            "/wiki/api/v2/pages/12345",
            v2_content("current", "1"),
        )
        .await;
        mount_answer(
            &server,
            "/wiki/api/v2/spaces/1",
            wiremock::ResponseTemplate::new(404),
        )
        .await;
        mount_move_content(&server, "12345", "page", "current", Some("ENG"), None).await;
        mount_v2_page_in(&server, "456", "2", "OPS").await;
        mount_move(&server, 0).await;

        let error = api
            .move_page(
                "12345",
                "456",
                MovePosition::Append,
                CrossSpaceMove::Refuse(None),
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("from space ENG to space OPS"), "{error}");
    }

    #[tokio::test]
    async fn a_folder_is_named_from_its_v2_read_alone() {
        let (server, api) = mock_api().await;
        mount_answer(
            &server,
            "/wiki/api/v2/folders/777",
            v2_content("trashed", "1"),
        )
        .await;

        let error = api
            .hint_page_or_blog_post(failure(404, NOT_FOUND_404), "777", ATTACHMENTS_CLI)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.starts_with("777 is a folder"), "{error}");
        assert_eq!(requested(&server).await, [FOLDER_LOOKUP]);
    }

    /// The two reads that say what content 777, no page or blog post, is: the
    /// published folder read, then v1 for what it does not have.
    const FOLDER_LOOKUP: &str = "GET /wiki/api/v2/folders/777";
    const TYPE_LOOKUP: &str = "GET /wiki/rest/api/content/777?expand=space&status=any";

    #[tokio::test]
    async fn other_content_is_named_with_the_callers_advice() {
        for (found, described, advice) in [
            (
                "folder",
                "a folder",
                "use `confluence folder get` or `confluence children` for a folder",
            ),
            ("whiteboard", "a whiteboard", OTHER_CLI.unreadable),
            ("database", "a database", OTHER_CLI.unreadable),
            ("embed", "an embed", OTHER_CLI.unreadable),
            ("slide", "a slide", OTHER_CLI.unreadable),
            ("attachment", "an attachment", OTHER_CLI.attachment),
            ("comment", "a comment", OTHER_CLI.comment),
        ] {
            for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
                for (status, body) in [(404, NOT_FOUND_404), (400, INVALID_400)] {
                    let (server, api) = mock_api().await;
                    mount_probe(&server, asked.other(), 404).await;
                    crate::test_support::mount_content_type(&server, "777", Some(found)).await;
                    let error = api
                        .hint_content_type(failure(status, body), asked, "777", BLOG_FLAG_CLI)
                        .await
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!("777 is {described}, not a {}: {advice}", asked.noun())
                    );
                    // The request's own failure is kept beneath the hint.
                    let full = format!("{error:#}");
                    assert!(full.contains(&format!("HTTP {status}")), "{full}");
                    assert!(error.downcast_ref::<AtlassianError>().is_some());
                    assert_eq!(
                        requested(&server).await,
                        [
                            format!("GET /wiki/api/v2/{}/777", asked.other().collection()),
                            FOLDER_LOOKUP.to_string(),
                            TYPE_LOOKUP.to_string(),
                        ]
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_request_for_a_page_or_blog_post_names_only_other_content() {
        let (server, api) = mock_api().await;
        crate::test_support::mount_content_type(&server, "777", Some("folder")).await;
        let error = api
            .hint_page_or_blog_post(failure(404, NOT_FOUND_404), "777", ATTACHMENTS_MCP)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "777 is a folder, not a page or blog post: a folder holds no attachments \
             (`confluence_folder_get` shows it)"
        );
        // Neither type is asked for: the request took both.
        assert_eq!(requested(&server).await, [FOLDER_LOOKUP, TYPE_LOOKUP]);
    }

    #[tokio::test]
    async fn a_type_lookup_that_names_no_other_content_keeps_the_error() {
        let answer = |content_type: &str| {
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": "777", "type": content_type}))
        };
        for response in [
            // The types the probes cover, and one unknown.
            answer("page"),
            answer("blogpost"),
            answer("ac:com.example:thing"),
            // No such content, and no answer.
            wiremock::ResponseTemplate::new(404),
            wiremock::ResponseTemplate::new(400),
            wiremock::ResponseTemplate::new(403),
            wiremock::ResponseTemplate::new(500),
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "777"})),
            wiremock::ResponseTemplate::new(200).set_body_string("<html></html>"),
        ] {
            let (server, api) = mock_api().await;
            mount_probe(&server, ConfluenceContentType::BlogPost, 404).await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/rest/api/content/777"))
                .respond_with(response)
                .mount(&server)
                .await;
            let kept = format!("{:#}", failure(404, NOT_FOUND_404).unwrap_err());
            let error = api
                .hint_content_type(
                    failure(404, NOT_FOUND_404),
                    ConfluenceContentType::Page,
                    "777",
                    BLOG_FLAG_CLI,
                )
                .await
                .unwrap_err();
            assert_eq!(format!("{error:#}"), kept);
            let error = api
                .hint_page_or_blog_post(failure(404, NOT_FOUND_404), "777", ATTACHMENTS_CLI)
                .await
                .unwrap_err();
            assert_eq!(format!("{error:#}"), kept);
            assert_eq!(
                requested(&server).await,
                [
                    "GET /wiki/api/v2/blogposts/777",
                    FOLDER_LOOKUP,
                    TYPE_LOOKUP,
                    FOLDER_LOOKUP,
                    TYPE_LOOKUP
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_plan_hints_only_when_its_first_read_fails() {
        // The item is read, then its old version is not found.
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/777"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Plan", "status": "current", "spaceId": "1",
                    "version": {"number": 3}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/777"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string(NOT_FOUND_404))
            .mount(&server)
            .await;
        mount_probe(&server, ConfluenceContentType::BlogPost, 200).await;
        let error = api
            .plan_version_restore_of(
                ConfluenceContentType::Page,
                "777",
                1,
                None,
                true,
                Some(RESTORE_CLI),
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("HTTP 404"), "{error:#}");
        assert!(!format!("{error:#}").contains("blog"), "{error:#}");
        assert_eq!(
            requested(&server).await,
            [
                "GET /wiki/api/v2/pages/777?body-format=atlas_doc_format",
                "GET /wiki/api/v2/pages/777?version=1",
            ]
        );
    }

    #[tokio::test]
    async fn an_id_no_content_has_keeps_the_error() {
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for probe in [404, 400] {
                let (server, api) = mock_api().await;
                mount_probe(&server, asked.other(), probe).await;
                crate::test_support::mount_content_type(&server, "777", None).await;
                let error = api
                    .hint_content_type(failure(404, NOT_FOUND_404), asked, "777", BLOG_FLAG_CLI)
                    .await
                    .unwrap_err();
                assert_eq!(
                    format!("{error:#}"),
                    format!("{:#}", failure(404, NOT_FOUND_404).unwrap_err())
                );
                assert_eq!(
                    requested(&server).await,
                    [
                        format!("GET /wiki/api/v2/{}/777", asked.other().collection()),
                        FOLDER_LOOKUP.to_string(),
                        TYPE_LOOKUP.to_string(),
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn an_unanswered_probe_offers_the_advice_as_a_possibility() {
        let (server, api) = mock_api().await;
        mount_probe(&server, ConfluenceContentType::BlogPost, 403).await;
        let error = api
            .hint_content_type(
                failure(404, NOT_FOUND_404),
                ConfluenceContentType::Page,
                "777",
                BLOG_FLAG_MCP,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "If 777 is a blog post, pass `blog: true` for a blog post"
        );

        let (server, api) = mock_api().await;
        mount_probe(&server, ConfluenceContentType::Page, 500).await;
        let error = api
            .hint_content_type(
                failure(404, NOT_FOUND_404),
                ConfluenceContentType::BlogPost,
                "777",
                READ_MCP,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "If 777 is a page, use `confluence_read` for a page"
        );

        // A probe that gets no answer at all says no more.
        let api = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "user@test.com", "token").unwrap(),
        );
        let error = api
            .hint_content_type(
                failure(404, NOT_FOUND_404),
                ConfluenceContentType::BlogPost,
                "777",
                BLOG_FLAG_CLI,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "If 777 is a page, drop `--blog` for a page"
        );
    }

    #[tokio::test]
    async fn other_results_are_returned_without_a_probe() {
        let (server, api) = mock_api().await;
        mount_probe(&server, ConfluenceContentType::BlogPost, 200).await;
        mount_probe(&server, ConfluenceContentType::Page, 200).await;
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            // A success.
            assert_eq!(
                api.hint_content_type(Ok(5), content_type, "777", BLOG_FLAG_CLI)
                    .await
                    .unwrap(),
                5
            );
            assert_eq!(
                api.hint_page_or_blog_post(Ok(5), "777", ATTACHMENTS_CLI)
                    .await
                    .unwrap(),
                5
            );
            let error = api
                .hint_page_or_blog_post::<()>(failure(403, "forbidden"), "777", ATTACHMENTS_CLI)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("777"), "{error:#}");
            // Failures that do not say the content is missing.
            for result in [
                failure(403, "forbidden"),
                failure(500, "oops"),
                failure(404, "<html><title>Not found</title></html>"),
                failure(
                    404,
                    r#"{"message":"null for uri: https://x","status-code":404}"#,
                ),
                Err(anyhow::anyhow!("not a request")),
            ] {
                let expected = format!("{:#}", result.as_ref().unwrap_err());
                let error = api
                    .hint_content_type(result, content_type, "777", BLOG_FLAG_CLI)
                    .await
                    .unwrap_err();
                assert_eq!(format!("{error:#}"), expected);
            }
        }
        assert!(requested(&server).await.is_empty());
    }

    #[test]
    fn each_content_type_names_the_other() {
        assert_eq!(
            ConfluenceContentType::Page.other(),
            ConfluenceContentType::BlogPost
        );
        assert_eq!(
            ConfluenceContentType::BlogPost.other(),
            ConfluenceContentType::Page
        );
    }
}

/// Finding and reading back whiteboards, databases and Smart Links with an
/// OAuth login that lacks their scopes, as the default one does
/// (rust-works/jiraiya#758).
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod oauth_container_tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::test_support::oauth_site::{gateway_path, OAuthSite};

    async fn site() -> (OAuthSite, ConfluenceApi) {
        let (site, client) = OAuthSite::start(3600).await;
        (site, ConfluenceApi::new(client))
    }

    async fn mount(site: &OAuthSite, verb: &str, wiki_path: &str, answer: ResponseTemplate) {
        Mock::given(method(verb))
            .and(path(gateway_path("confluence", wiki_path)))
            .respond_with(answer)
            .mount(&site.server)
            .await;
    }

    async fn get(site: &OAuthSite, wiki_path: &str, answer: ResponseTemplate) {
        mount(site, "GET", wiki_path, answer).await;
    }

    fn json(body: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    /// The gateway's answer to a token without the operation's scope.
    fn refused() -> ResponseTemplate {
        ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "code": 401,
            "message": "Unauthorized; scope does not match",
        }))
    }

    async fn refuse(site: &OAuthSite, collections: &[&str]) {
        for collection in collections {
            get(site, &format!("/wiki/api/v2/{collection}/123"), refused()).await;
        }
    }

    /// What reading ID 123 as a page answers.
    fn not_a_page() -> anyhow::Error {
        AtlassianError::ApiRequestFailed {
            status: 404,
            body: "no page here".to_string(),
        }
        .into()
    }

    async fn find(api: &ConfluenceApi) -> Result<Option<ChildPage>> {
        api.find_container("123", &not_a_page()).await
    }

    /// The default login's refusals. Every other read answers 404.
    const DEFAULT_LOGIN: [&str; 3] = ["whiteboards", "databases", "embeds"];

    fn v1_content(content_type: &str, status: &str) -> ResponseTemplate {
        json(serde_json::json!({"type": content_type, "status": status, "title": "Board"}))
    }

    #[tokio::test]
    async fn a_refused_type_does_not_stop_the_others_being_asked() {
        let (site, api) = site().await;
        refuse(&site, &["whiteboards"]).await;
        get(
            &site,
            "/wiki/api/v2/databases/123",
            json(serde_json::json!({"id": "123", "title": "Data", "status": "current"})),
        )
        .await;

        let found = find(&api).await.unwrap().unwrap();

        assert_eq!(found.content_type, "database");
        assert_eq!(found.title, "Data");
    }

    #[tokio::test]
    async fn an_id_of_a_refused_type_is_named_with_its_scope() {
        let (site, api) = site().await;
        refuse(&site, &DEFAULT_LOGIN).await;
        get(
            &site,
            "/wiki/rest/api/content/123",
            v1_content("whiteboard", "current"),
        )
        .await;

        let error = find(&api).await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in [
            "123 is a whiteboard, which this OAuth login could not read",
            "read:whiteboard:confluence",
            "only when `--scope` names it",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("read:database:confluence"), "{text}");
    }

    #[tokio::test]
    async fn an_id_nothing_can_tell_of_names_every_scope_that_was_refused() {
        let (site, api) = site().await;
        refuse(&site, &DEFAULT_LOGIN).await;
        refuse(&site, &["slides"]).await;

        let error = find(&api).await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in [
            "No page 123 was found, and whether it is a whiteboard, a database or an embed \
             could not be told",
            "`read:whiteboard:confluence`, `read:database:confluence` and \
             `read:embed:confluence`",
            "`jiraiya login --scope`",
            "no page here",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // Atlassian publishes no scope for a slide.
        assert!(!text.contains("slide"), "{text}");
    }

    #[tokio::test]
    async fn one_refused_type_is_named_alone() {
        let (site, api) = site().await;
        refuse(&site, &["embeds"]).await;
        // A v1 answer without a type tells nothing.
        get(
            &site,
            "/wiki/rest/api/content/123",
            json(serde_json::json!({})),
        )
        .await;

        let text = format!("{:#}", find(&api).await.unwrap_err());

        assert!(
            text.contains("whether it is an embed could not be told"),
            "{text}"
        );
        assert!(
            text.contains("which need `read:embed:confluence`."),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_id_the_v1_read_shows_to_be_something_else_is_left_to_the_caller() {
        for (content_type, status) in [
            ("blogpost", "current"),
            ("attachment", "current"),
            // Not downloaded whatever the login may read.
            ("whiteboard", "trashed"),
        ] {
            let (site, api) = site().await;
            refuse(&site, &DEFAULT_LOGIN).await;
            get(
                &site,
                "/wiki/rest/api/content/123",
                v1_content(content_type, status),
            )
            .await;

            let found = find(&api).await.unwrap();

            assert!(found.is_none(), "{content_type} {status}");
        }
    }

    #[tokio::test]
    async fn a_refused_slide_read_names_no_scope() {
        // Nothing says what it is, so it is as for any ID nothing has.
        let (site, api) = site().await;
        refuse(&site, &["slides"]).await;
        assert!(find(&api).await.unwrap().is_none());

        // The v1 read says it is a slide.
        get(
            &site,
            "/wiki/rest/api/content/123",
            v1_content("slide", "current"),
        )
        .await;
        let text = format!("{:#}", find(&api).await.unwrap_err());
        assert!(text.contains("123 is a slide"), "{text}");
        assert!(text.contains("does not know which scope"), "{text}");
    }

    #[tokio::test]
    async fn a_v1_read_that_fails_is_reported_not_taken_for_a_missing_scope() {
        let (site, api) = site().await;
        refuse(&site, &DEFAULT_LOGIN).await;
        get(
            &site,
            "/wiki/rest/api/content/123",
            ResponseTemplate::new(500).set_body_string("v1 is down"),
        )
        .await;

        let error = find(&api).await.unwrap_err();

        assert!(!is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in ["Failed to tell what content 123 is", "v1 is down"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[tokio::test]
    async fn a_blog_post_is_told_by_its_published_read() {
        let (site, api) = site().await;
        refuse(&site, &DEFAULT_LOGIN).await;
        get(
            &site,
            "/wiki/api/v2/blogposts/123",
            json(serde_json::json!({"id": "123", "status": "current", "spaceId": "98"})),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(gateway_path(
                "confluence",
                "/wiki/rest/api/content/123",
            )))
            .respond_with(ResponseTemplate::new(410))
            .expect(0)
            .mount(&site.server)
            .await;

        assert!(find(&api).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_v1_read_that_is_gone_does_not_say_what_the_id_is() {
        let (site, api) = site().await;
        refuse(&site, &DEFAULT_LOGIN).await;
        get(
            &site,
            "/wiki/rest/api/content/123",
            ResponseTemplate::new(410).set_body_string("Gone"),
        )
        .await;

        let error = find(&api).await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        assert!(text.contains("could not be told"), "{text}");
        assert!(text.contains("read:whiteboard:confluence"), "{text}");
    }

    #[tokio::test]
    async fn only_the_scopes_the_login_lacks_are_asked_for() {
        let (site, client) = OAuthSite::start_granted(3600, &["read:whiteboard:confluence"]).await;
        let api = ConfluenceApi::new(client);
        refuse(&site, &["whiteboards", "databases"]).await;

        let text = format!("{:#}", find(&api).await.unwrap_err());

        assert!(
            text.contains("whether it is a database could not be told"),
            "{text}"
        );
        assert!(!text.contains("read:whiteboard:confluence"), "{text}");
    }

    #[tokio::test]
    async fn a_read_refused_despite_its_scope_does_not_ask_for_it_again() {
        let (site, client) = OAuthSite::start_granted(3600, &["read:whiteboard:confluence"]).await;
        let api = ConfluenceApi::new(client);
        refuse(&site, &["whiteboards"]).await;

        let error = find(&api).await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
        let text = format!("{error:#}");
        for part in [
            "Whether 123 is a whiteboard could not be told",
            "adding scopes is unlikely to help",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[tokio::test]
    async fn another_failure_after_a_refusal_is_reported() {
        let (site, api) = site().await;
        refuse(&site, &["whiteboards"]).await;
        get(
            &site,
            "/wiki/api/v2/databases/123",
            ResponseTemplate::new(403),
        )
        .await;

        let text = format!("{:#}", find(&api).await.unwrap_err());

        assert!(text.contains("403"), "{text}");
    }

    #[tokio::test]
    async fn a_container_that_cannot_be_parsed_is_reported() {
        let (site, api) = site().await;
        refuse(&site, &["whiteboards"]).await;
        get(
            &site,
            "/wiki/api/v2/databases/123",
            json(serde_json::json!([])),
        )
        .await;

        let text = format!("{:#}", find(&api).await.unwrap_err());

        assert!(
            text.contains("Failed to parse the database response"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_refused_slide_listing_does_not_replace_the_pages_not_found() {
        let (site, api) = site().await;
        get(&site, "/wiki/api/v2/slides/123/direct-children", refused()).await;

        let error = api.get_children("123").await.unwrap_err();

        assert!(is_not_found(&error), "{error:#}");
        let text = format!("{error:#}");
        assert!(text.contains("whether it is a slide"), "{text}");
    }

    #[tokio::test]
    async fn a_refused_page_listing_is_reported_as_it_is() {
        let (site, api) = site().await;
        get(&site, "/wiki/api/v2/pages/123/direct-children", refused()).await;

        let error = api.get_children("123").await.unwrap_err();

        assert!(is_scope_mismatch(&error), "{error:#}");
    }

    /// A move of whiteboard 123 under 9, whose v2 read is refused. The v1
    /// read answers `content`.
    async fn moved_whiteboard(content: serde_json::Value) -> MovedPage {
        let (site, api) = site().await;
        get(&site, "/wiki/rest/api/content/123", json(content)).await;
        mount(
            &site,
            "PUT",
            "/wiki/rest/api/content/123/move/append/9",
            json(serde_json::json!({"pageId": "123"})),
        )
        .await;
        refuse(&site, &["whiteboards"]).await;
        get(
            &site,
            "/wiki/api/v2/whiteboards/123/ancestors",
            json(serde_json::json!({"results": [
                {"id": "1", "type": "page"},
                {"id": "9", "type": "folder"},
            ]})),
        )
        .await;
        api.move_page("123", "9", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_moved_whiteboard_is_read_back_without_its_scope() {
        let moved = moved_whiteboard(serde_json::json!({
            "type": "whiteboard", "status": "current", "title": "Board",
            "space": {"key": "ENG"},
        }))
        .await;

        assert_eq!(moved.title.as_deref(), Some("Board"));
        assert_eq!(moved.parent_id.as_deref(), Some("9"));
        assert_eq!(moved.space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.warning, None);
    }

    #[tokio::test]
    async fn a_moved_whiteboard_whose_title_stays_unknown_is_warned_of_with_the_scope() {
        let moved = moved_whiteboard(serde_json::json!({
            "type": "whiteboard", "status": "current", "space": {"key": "ENG"},
        }))
        .await;

        assert_eq!(moved.title, None);
        assert_eq!(
            moved.ancestors,
            Some(vec!["1".to_string(), "9".to_string()])
        );
        let warning = moved.warning.unwrap();
        assert!(warning.contains("read:whiteboard:confluence"), "{warning}");
    }

    /// A moved folder's title is the one its published read gave, should the
    /// read of it back then be refused.
    #[tokio::test]
    async fn a_moved_folder_keeps_the_title_of_its_published_read() {
        let (site, api) = site().await;
        // Read before the move and for its type after it, then refused.
        Mock::given(method("GET"))
            .and(path(gateway_path("confluence", "/wiki/api/v2/folders/123")))
            .respond_with(json(serde_json::json!({
                "id": "123", "status": "current", "spaceId": "98", "title": "Plans"
            })))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&site.server)
            .await;
        refuse(&site, &["folders"]).await;
        get(
            &site,
            "/wiki/api/v2/spaces/98",
            json(serde_json::json!({"id": "98", "key": "ENG"})),
        )
        .await;
        mount(
            &site,
            "PUT",
            "/wiki/rest/api/content/123/move/append/9",
            json(serde_json::json!({"pageId": "123"})),
        )
        .await;
        get(
            &site,
            "/wiki/api/v2/folders/123/ancestors",
            json(serde_json::json!({"results": [{"id": "9", "type": "page"}]})),
        )
        .await;

        let moved = api
            .move_page("123", "9", MovePosition::Append, CrossSpaceMove::Allow)
            .await
            .unwrap();

        assert_eq!(moved.title.as_deref(), Some("Plans"));
        assert_eq!(moved.parent_id.as_deref(), Some("9"));
        assert_eq!(moved.space_key.as_deref(), Some("ENG"));
        assert_eq!(moved.warning, None);
    }

    /// The paths built in loops over the collections have rows, whether or not
    /// a test sends each.
    #[test]
    fn every_operation_of_the_collections_has_a_row() {
        let mut paths = Vec::new();
        for (content_type, collection) in TREE_COLLECTIONS {
            let item = format!("/wiki/api/v2/{collection}/1");
            // No scope is published for a slide: its read has no row.
            if content_type != "slide" {
                paths.push(item.clone());
            }
            paths.push(format!("{item}/ancestors"));
            paths.push(format!("{item}/direct-children"));
        }
        for collection in ATTACHMENT_COLLECTIONS {
            paths.push(format!("/wiki/api/v2/{collection}/1/attachments"));
        }
        for collection in ["footer-comments", "inline-comments"] {
            paths.push(format!("/wiki/api/v2/{collection}/1/children"));
            paths.push(format!("/wiki/api/v2/{collection}/1/versions/1"));
        }
        for path in paths {
            assert!(!oauth_scopes::scopes_of("GET", &path).is_empty(), "{path}");
        }
    }
}
