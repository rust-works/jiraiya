//! MCP tool handlers for Confluence operations.
//!
//! Each handler builds an [`AtlassianClient`] via `create_client` and then
//! delegates to the same API methods that the CLI uses under
//! `src/cli/atlassian/confluence/`, so the MCP surface and the CLI share a
//! single implementation.

use super::truncate::{
    build_record_result, build_truncated_result, shorten_reason, warned_write_result,
    whole_document_result, write_result,
};
use std::path::PathBuf;
use std::sync::Arc;

use std::borrow::Cow;

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_patch::SectionSelector;
use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::comment_body::{check_comment_body, render_comment_body_jfm};
use crate::atlassian::confluence_api::{
    check_comment_body_storage, former_parent_note, inactive_entry_note, label_names,
    owner_unchanged_message, partition_labels, request_path, version_restore_path,
    AttachmentDeleteTarget, ConfluenceApi, ContentRemoval, NewStorageContent, OnReplies,
    RestrictionSubject, SubtreeDeletePlan, SubtreeDeleteReport, SubtreeItem, ATTACHMENTS_MCP,
    BLOG_FLAG_MCP, DELETE_MCP, DOWNLOAD_MCP, LABELS_MCP, LONG_TASK_WAIT_INTERVAL, OWNER_MCP,
    PUBLISH_MCP, READ_MCP, READ_TO_FILE_MCP, RESTORED_PAGE_PLACE, RESTORE_MCP, SUBTREE_MCP,
    WRITE_MCP,
};
use crate::atlassian::confluence_links::{body_warnings, check_body, LinkWrite};
use crate::atlassian::confluence_media::{
    check_comment_unknown_media, check_unknown_media, resolve_write_media, BodyWrite, CommentWrite,
    OnUnknownMedia, RebuiltMedia,
};
use crate::atlassian::confluence_task::{TaskPage, TaskQuery, TaskStatus};
use crate::atlassian::confluence_types::{
    check_page_title, ChildPage, CommentKind, ConfluenceAttachment, ConfluenceAttachmentPage,
    ConfluenceComment, ConfluenceContentType, ConfluenceLongTask, ConfluenceSpacePage,
    ContentParent, CopiedPage, CopyDestination, CopyItem, CopyOptions, CrossSpaceMove,
    GeneralAccess, MovePosition, NewContentOptions, NewFolder, PageStatus, PageSummaryPage,
    RestrictionReadOptions, SearchExcerpt, TitleOptions, WatchTarget, WatcherListOptions,
    PAGE_CONTENT_TYPE,
};
use crate::atlassian::confluence_write::{
    check_target, check_version_message, describes_other_target, draft_message_warning,
    name_refused_target, no_new_version_message, plan_page_write, unchanged_message,
    unrecorded_message_note, would_update_verdict, OnMismatch, OnStaleVersion, PageContent,
    INVALID_VERDICT, NO_CHANGES_VERDICT, UNKNOWN_VERDICT,
};
use crate::atlassian::create::{
    prepend_warnings, resolve_confluence_create, DocumentSite, ShadowedField,
};
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::document::{
    content_item_to_document, declares_jfm_frontmatter, opens_frontmatter, strip_bom,
};
use crate::atlassian::editor_draft::{check_restore_draft, check_write_draft, OnEditorDraft};
use crate::atlassian::inline_comment::{
    audit_inline_comments, check_restore_anchors, check_write_anchors_after,
    reanchor_inline_comment, OnDetach,
};
use crate::atlassian::media_embed::{
    confluence_jfm, embed_body, has_embeddable_images, ConfluenceAttachmentStore,
};
use crate::atlassian::pasted_url::offline_reason;
use crate::atlassian::raw_body::{check_raw_body, RawFormat};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::section_view::{refuse_view, section_document};
use crate::atlassian::warnings;
use crate::cli::atlassian::confluence::comment::{
    describe_added_comment, describe_added_inline_comment, fetch_comments, limit_comments,
    replies_left_out, reply_headline, reply_notes, CommentKindFilter,
};
use crate::cli::atlassian::confluence::download::{
    run_download_until, DownloadCancelled, DownloadFormat, DownloadParams, Downloaded, OldCopy,
    OnConflict,
};
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;
use crate::utils::download::{ensure_nothing_overwritten, save_download};
use crate::utils::path::attachment_filename;

use super::cancel::{tool_error_or_cancelled, Cancelled, TaskCall};
use super::confluence_storage;
use super::confluence_template_tools::{run_create_tool, ConfluenceCreateToolParams};
use super::content_input::{name_blank_comment_file, require_content_input, resolve_content_input};
use super::dry_run::{
    dry_run_deletes_yaml, dry_run_no_change_yaml, dry_run_outcome_yaml, dry_run_request_yaml,
    dry_run_requests_yaml, dry_run_skipped_yaml,
};
use super::error::tool_error;
use super::local_path::resolve_local_path;
use super::output_file::{prepare_output_file, OutputFile};
use super::patch_tools::{SectionReadParams, SECTION_NOT_ADF};
use super::server::JiraiyaServer;
use super::toolsets::ToolAccess;
use super::warnings_yaml::prepend_warnings_key;

// ── Parameter structs ───────────────────────────────────────────────

/// Parameters for the `confluence_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceReadParams {
    /// Confluence page ID (e.g., "12345678").
    pub id: String,
    /// Output format: `"jfm"` (default, AI-friendly markdown), `"adf"`
    /// (raw ADF JSON), or `"storage"` (Confluence XHTML storage format).
    /// Cloud gives storage format to read only. On Server and Data Center it
    /// is the one format that works: the body is returned as it is, then the
    /// version, which a write back takes as `expected_version`.
    #[serde(default)]
    pub format: Option<String>,
    /// Read a specific historical version instead of the current head (e.g.
    /// `3`). Confluence stores each version as an immutable snapshot; omit for
    /// the latest. Useful for seeing what a reviewer was reading when they
    /// posted a comment.
    #[serde(default)]
    pub version: Option<u32>,
    /// Return the page as it shows instead of its source: macros (includes,
    /// excerpts, the table of contents, Jira issues and so on) are expanded by
    /// Confluence and the result is readable markdown. Read-only: no tool
    /// writes it back, so read without it to edit. Cannot be combined with
    /// `format` or `section`. Defaults to false.
    #[serde(default)]
    pub rendered: Option<bool>,
    /// `section`, `level` and `occurrence`: return one section.
    #[serde(flatten)]
    pub section: SectionReadParams,
}

/// Parameters for the `confluence_read_to_file` tool: those of
/// `confluence_read`, plus where to write the result.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceReadToFileParams {
    /// The page to read and how, as for `confluence_read`.
    #[serde(flatten)]
    pub read: ConfluenceReadParams,
    /// The file to write the rendered content to (e.g. `~/page.md`). A
    /// relative path resolves against the MCP server's working directory and
    /// a leading `~` against the home directory; the summary's `path` is the
    /// absolute path written. Fails, before fetching, if a file is already
    /// there, unless `overwrite` is true.
    pub output_file: String,
    /// Replaces a file already at `output_file`. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `confluence_search` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSearchParams {
    /// Raw Confluence CQL query (e.g., `space = ENG AND title ~ "architecture"`).
    /// When provided it is used verbatim, and the convenience filters below
    /// must be left out. Optional — supply either `cql` or at least one filter.
    #[serde(default)]
    pub cql: Option<String>,
    /// Convenience filter: space key. ANDed with `title` (and a page-type
    /// clause) when `cql` is not provided.
    #[serde(default)]
    pub space: Option<String>,
    /// Convenience filter: words in the page title, matched by Confluence's
    /// `title ~` text search — whole words, not parts of words. End a word
    /// with `*` for a prefix (e.g. `chil*`). Hyphenated prefix terms (e.g.
    /// `a-b*`) return nothing because Confluence splits on `-`; search the
    /// leading word or separate words instead. ANDed with the other filters
    /// when `cql` is not provided.
    #[serde(default)]
    pub title: Option<String>,
    /// Convenience filter: words anywhere in the title, body or labels
    /// (Confluence's `text ~` full-text search). ANDed with the other filters
    /// when `cql` is not provided.
    #[serde(default)]
    pub text: Option<String>,
    /// Convenience filter: the content types to find, e.g. `["page",
    /// "blogpost"]` (also `attachment`, `comment`, `folder`, `space`).
    /// Defaults to pages. Cannot be combined with `cql`.
    #[serde(default, rename = "type")]
    pub types: Option<Vec<String>>,
    /// Excerpt returned with each hit: `highlight` (the text around the
    /// match; the default), `indexed` (the start of the indexed text) or
    /// `none`. Applies to `cql` searches too.
    #[serde(default)]
    pub excerpt: Option<String>,
    /// Maximum number of results. Defaults to 20.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCreateParams {
    /// JFM document (YAML frontmatter + markdown body), e.g. the output of
    /// `confluence_read` with the frontmatter edited. When provided,
    /// `space_key`, `title` and `parent_id` are taken from the frontmatter and
    /// the body becomes the page body — so the read → edit → create round-trip
    /// works. The frontmatter needs only `type: confluence`, and may be left
    /// out altogether: the `space_key`/`title`/`parent_id` parameters below
    /// supply what it does not say, and override what it does (a warning is
    /// returned when they do); passing `content` together with `document` is an
    /// error. See resource `jiraiya://specs/jfm`.
    #[serde(default)]
    pub document: Option<String>,
    /// Filesystem path the server reads the JFM `document` from, instead of
    /// `document`. Prefer this when the document is already on disk — it avoids
    /// re-emitting the whole document inline. Mutually exclusive with `document`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub document_path: Option<String>,
    /// Target Confluence space key (e.g., `"ENG"`). Required unless `document`
    /// carries a `space_key:`. Overrides frontmatter.
    #[serde(default)]
    pub space_key: Option<String>,
    /// Page title. Required unless `document` carries one. Overrides frontmatter.
    #[serde(default)]
    pub title: Option<String>,
    /// Page body. Parsed according to `format`. Required unless `document` is
    /// provided (and rejected when it is — the document body is the page body).
    /// The body alone: one that opens with JFM frontmatter is refused, so pass
    /// a whole document as `document`.
    ///
    /// For `format = "jfm"` (the default), this is GitHub-style markdown,
    /// NOT Confluence wiki markup. Use `##` not `h2.`, triple-backtick fences
    /// not `{code}`, backtick inline code not `{{...}}`. Full reference:
    /// MCP resource `jiraiya://specs/jfm`.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the page body from, instead of
    /// `content`. Prefer this when the body is already on disk — it avoids
    /// re-emitting the whole body inline. Mutually exclusive with `content`
    /// (and, like `content`, rejected when `document`/`document_path` is given).
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Optional ID of the page or folder to create the page under (e.g.
    /// `12345678`). Overrides frontmatter `parent_id:`.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Format of `content`: `"jfm"` (default markdown), `"adf"` (raw ADF
    /// JSON), or `"storage"` on Confluence Server and Data Center, which sends
    /// `content` as it is and needs `space_key` and `title`.
    /// Ignored for the `document` path (a document is always JFM).
    #[serde(default)]
    pub format: Option<String>,
    /// Creates from a body (or a template) holding media the new content would
    /// not show: media of a stored file, such as another page's attachment,
    /// which Confluence keeps by file name alone (a file of that name uploaded
    /// to the new content then shows), and media whose attachment Confluence
    /// cannot find (`id=UNKNOWN_MEDIA_ID`), which it stores as
    /// `UNKNOWN_ATTACHMENT`. Without it such a create (and its dry run) is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// When true, validate, make the create's checks against the site (the
    /// space, the title and the parent), and return the would-be request
    /// (method, path, body) without creating the page. With
    /// `format: "storage"` only the input is checked: nothing is read from the
    /// site. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_write` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWriteParams {
    /// Confluence page ID.
    pub id: String,
    /// New page body, supplied inline. Mutually exclusive with `content_path`;
    /// exactly one of the two is required.
    ///
    /// For `format = "jfm"` (the default), this is GitHub-style markdown,
    /// NOT Confluence wiki markup. Use `##` not `h2.`, triple-backtick fences
    /// not `{code}`, backtick inline code not `{{...}}`. Full reference:
    /// MCP resource `jiraiya://specs/jfm`.
    ///
    /// Preserve the inline-comment anchor spans (`annotation-id`) and the
    /// `localId` attributes from the original `confluence_read` output. A body
    /// that drops the span of an open inline comment would detach the comment,
    /// so it is refused unless `detach_comments` is set.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the body from, instead of `content`.
    /// Prefer this when the body is already on disk (e.g. edited via
    /// `confluence_read_to_file`): the assistant avoids re-emitting the
    /// whole page inline, which for large pages is slow. Mutually exclusive with
    /// `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Format of `content`: `"jfm"` (default markdown), `"adf"` (raw ADF
    /// JSON), or `"storage"` on Confluence Server and Data Center, which sends
    /// `content` as it is as the body, keeps the title, and needs
    /// `expected_version` or `ignore_version`.
    #[serde(default)]
    pub format: Option<String>,
    /// With `format: "storage"`, the version the new body was written from
    /// (`confluence_read` reports it). The write is refused if the page has
    /// changed since.
    #[serde(default)]
    pub expected_version: Option<u32>,
    /// Writes a document whose frontmatter describes another page, site or
    /// content type, applying only its title and body. Warns if the body
    /// carries borrowed `annotation` marks or attachment media from another
    /// page. Without it such a document is refused. Defaults to `false`.
    #[serde(default)]
    pub allow_mismatch: bool,
    /// Overwrites the page even when it has changed since the `version` in the
    /// document's frontmatter, or, for a live doc, since its `digest`. Without
    /// it such a stale document is refused. Defaults to `false`.
    #[serde(default)]
    pub ignore_version: bool,
    /// Writes a body that drops the `annotation-id` span of an open inline
    /// comment, detaching the comment from the text: it stays open but
    /// highlights nothing. Without it such a write (and its dry run) is
    /// refused, naming the comments. Defaults to `false`.
    #[serde(default)]
    pub detach_comments: bool,
    /// Writes a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`, as for an attachment in the trash), which
    /// Confluence stores as `UNKNOWN_ATTACHMENT`, unlinking them for good.
    /// Unchanged media already on the page keeps its original `ri:attachment`
    /// from storage format without this parameter; any other unknown media (and
    /// an offline dry run) is refused without it. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Sends the write even when the content has the page's own title and
    /// body. Without it such a write is skipped, and the result says so,
    /// unless `version_message` is given. Confluence may accept the sent write
    /// without making a new version, and the result then says that. Defaults
    /// to `false`.
    #[serde(default)]
    pub allow_unchanged: bool,
    /// Writes even though the page's draft in the Confluence editor differs
    /// from the page, discarding unpublished changes it may hold. Without it a
    /// write (and its dry run) to a published page with such a draft is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// A message to store with the new version, which `confluence_history`
    /// shows. A write with one is sent even when the content has the page's
    /// own title and body, except to a draft, which keeps no message. Cannot
    /// be blank.
    #[serde(default)]
    pub version_message: Option<String>,
    /// When true, validate, read the page to check the content against it, and
    /// return the would-be request (method, path, body) without updating the
    /// page. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the page and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`. A dry run
    /// uploads nothing.
    #[serde(default)]
    pub upload_images: bool,
}

/// Parameters for the `confluence_delete` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceDeleteParams {
    /// Confluence page ID.
    pub id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Deletes the page permanently instead of moving it to the trash. A page
    /// not yet in the trash is moved there first; a page already there can
    /// only be purged.
    /// Requires space admin permission.
    #[serde(default)]
    pub purge: Option<bool>,
    /// Discards a draft that has never been published. Confluence deletes it
    /// permanently: it does not go to the trash. Cannot be combined with
    /// `purge`.
    #[serde(default)]
    pub draft: Option<bool>,
    /// Moves the page and every page and folder under it to the space's trash,
    /// leaves first, instead of moving its children up (Confluence Cloud
    /// only). Cannot be combined with `purge` or `draft`. First call with
    /// `dry_run: true` to list the subtree and obtain `count`, then pass
    /// `confirm: true` and `expected_count` set to `count`. Defaults to
    /// `false`.
    #[serde(default)]
    pub recursive: bool,
    /// With `recursive: true`, the `count` returned by `dry_run: true` (root
    /// page included). Required when `recursive: true` and `dry_run: false`, so
    /// pages added beneath the root are never trashed unseen; rejected without
    /// `recursive: true`.
    #[serde(default)]
    pub expected_count: Option<usize>,
    /// Reads the page (and, with `recursive: true`, the whole subtree) and
    /// returns what the delete would do, and the requests it would send,
    /// without deleting anything; fails where the delete would be refused.
    /// Does not need `confirm`. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_publish` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePublishParams {
    /// Confluence page ID.
    pub id: String,
    /// When true, return the would-be request (method, path, body) without
    /// publishing the page. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_set_owner` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSetOwnerParams {
    /// Confluence page ID.
    pub id: String,
    /// Atlassian `accountId` of the new owner (see `confluence_user_search`).
    pub account_id: String,
    /// Sends the change even when the account already owns the page. Without
    /// it nothing is sent, and the result says so. Defaults to `false`.
    #[serde(default)]
    pub allow_unchanged: bool,
    /// Changes the owner even though the page's draft in the Confluence editor
    /// differs from the page, discarding unpublished changes it may hold.
    /// Without it such a change (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// Must be `true` to confirm the change; without it the tool refuses. Not
    /// needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the page and its editor draft and return the would-be
    /// request (`outcome`, method, path, body) without changing the owner
    /// (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceRestoreParams {
    /// Confluence page ID.
    pub id: String,
    /// Restores this earlier version of a published page, as a new version.
    /// Omit it to restore the page from the trash instead.
    #[serde(default)]
    pub version: Option<u32>,
    /// The message of the new version that restoring `version` makes.
    #[serde(default)]
    pub message: Option<String>,
    /// Also restores the title the version had (with `version`). Refused
    /// when another page of the space holds that title now. Defaults to
    /// `false`, which keeps the current title.
    #[serde(default)]
    pub restore_title: bool,
    /// Restores a `version` that lacks the highlight of open inline comments
    /// the current body has, detaching them from the text: they stay open but
    /// highlight nothing. Without it such a restore is refused, dry run
    /// included. Defaults to `false`.
    #[serde(default)]
    pub detach_comments: bool,
    /// Restores a `version` even though the page's draft in the Confluence
    /// editor differs from the page, discarding unpublished changes it may
    /// hold. Without it such a restore is refused, dry run included. Defaults
    /// to `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// When true, return the would-be request (method, path, body) without
    /// restoring anything, after the checks the restore makes, inline comments
    /// included. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_move` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceMoveParams {
    /// ID of the Confluence page or folder to move (e.g. `12345678`).
    pub page_id: String,
    /// Target page or folder ID — new parent for `position: "append"`, or
    /// sibling reference for `"before"`/`"after"`.
    pub target_id: String,
    /// Position relative to the target. Defaults to `"append"`.
    /// Accepted values: `"append"` (target becomes new parent), `"before"`,
    /// `"after"`.
    #[serde(default)]
    pub position: Option<String>,
    /// Allows a move into another space: the page or folder, with everything
    /// under it, goes to the target's space, which changes their permissions,
    /// URLs and search scope. Without it a target in another space is refused
    /// and nothing is moved. Defaults to `false`.
    #[serde(default)]
    pub allow_cross_space: bool,
}

/// Parameters for the `confluence_copy` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCopyParams {
    /// Source page ID to copy.
    pub page_id: String,
    /// Destination parent page or folder ID the copy (or, with `recursive`,
    /// the copied tree) is placed under. Give this or `space_key`.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Copies the page to the top level of this space (a key) instead of
    /// under a parent. Not with `recursive`, which needs `parent_id`.
    #[serde(default)]
    pub space_key: Option<String>,
    /// Title for the new page. Required without `recursive`, and not taken
    /// with it: a tree copy keeps the titles, changed only by `title_prefix`
    /// and `title_search`/`title_replace`.
    #[serde(default)]
    pub title: Option<String>,
    /// Copies the page with all its descendants, as a Confluence long-running
    /// task. Defaults to `false`.
    #[serde(default)]
    pub recursive: bool,
    /// With `recursive`: text put before the title of every copied page.
    /// Titles must be unique within a space, so a tree copy into the source's
    /// own space needs this or `title_search`.
    #[serde(default)]
    pub title_prefix: Option<String>,
    /// With `recursive`: text replaced by `title_replace` in the title of
    /// every copied page. Give both or neither.
    #[serde(default)]
    pub title_search: Option<String>,
    /// With `recursive`: what replaces `title_search` (may be empty).
    #[serde(default)]
    pub title_replace: Option<String>,
    /// What the copy carries over: any of `attachments`, `labels`,
    /// `permissions` (restrictions) and `properties`. Defaults to
    /// `[attachments, labels, properties]`; `[]` carries nothing.
    #[serde(default)]
    pub include: Option<Vec<CopyItem>>,
    /// With `recursive`: wait up to 60 s for the task and include its result.
    /// Defaults to `true`; `false` returns the task ID for
    /// `confluence_long_task_status`.
    #[serde(default)]
    pub wait: Option<bool>,
}

/// Parameters for the `confluence_long_task_status` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceLongTaskStatusParams {
    /// The long-running task ID, as `confluence_copy` with `recursive` or
    /// `confluence_archive` returned it.
    pub task_id: String,
}

/// Parameters for the `confluence_watcher_list` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWatcherListParams {
    /// Confluence page or blog post (content) ID, e.g. `"12345678"`. Give
    /// this or `space`.
    #[serde(default)]
    pub content_id: Option<String>,
    /// Key of a space (e.g. `ENG`), instead of a page.
    #[serde(default)]
    pub space: Option<String>,
    /// When true, also list the watchers of the page's space. For
    /// `content_id` only. Defaults to `false`.
    #[serde(default)]
    pub include_space: bool,
    /// When true, include each watcher's email address, where Confluence
    /// gives it. Defaults to `false`.
    #[serde(default)]
    pub include_email: bool,
    /// Number of entries to leave out from the start of the listing, to go on
    /// from an answer that was cut short (e.g. `500`). `total` still counts
    /// every entry. Defaults to `0`.
    #[serde(default)]
    pub offset: usize,
}

/// Parameters for the `confluence_watcher_{status,add}` tools.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWatchParams {
    /// Confluence page (content) ID. Give this, `space` or `label`.
    #[serde(default)]
    pub content_id: Option<String>,
    /// Key of a space (e.g. `ENG`), instead of a page.
    #[serde(default)]
    pub space: Option<String>,
    /// Name of a label, instead of a page.
    #[serde(default)]
    pub label: Option<String>,
    /// Atlassian `accountId` of the user; on Server and Data Center a user
    /// name, or `key:` and a user key. Defaults to the authenticated user.
    #[serde(default)]
    pub account_id: Option<String>,
}

impl ConfluenceWatchParams {
    /// The page, space or label these parameters name.
    fn target(&self) -> Result<WatchTarget<'_>> {
        WatchTarget::from_parts(
            self.content_id.as_deref(),
            self.space.as_deref(),
            self.label.as_deref(),
        )
    }
}

/// Parameters for the `confluence_watcher_remove` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceWatcherRemoveParams {
    /// The page, space or label, and the user to stop watching it.
    #[serde(flatten)]
    pub watch: ConfluenceWatchParams,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the watch and return the would-be request (`outcome`,
    /// method, path), or say there is nothing to remove, without removing it
    /// (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_space_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpaceGetParams {
    /// Space key (e.g. `ENG`) or space ID (all digits).
    pub space: String,
}

/// Parameters for the `confluence_restriction_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceRestrictionGetParams {
    /// ID of a Confluence page, blog post, folder or other content.
    pub content_id: String,
    /// When true, also return as `inherited` the view restrictions of the
    /// ancestors that have one. Reads the ancestors, and the restrictions of
    /// each. Defaults to `false`.
    #[serde(default)]
    pub inherited: bool,
    /// When true, include each user's email address, where Confluence gives
    /// it. Defaults to `false`.
    #[serde(default)]
    pub include_email: bool,
}

/// Parameters for the `confluence_restriction_grant` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceRestrictionSubjectParams {
    /// ID of a Confluence page, blog post, folder or other content.
    pub content_id: String,
    /// Operation the restriction applies to — `"read"` or `"update"`.
    pub operation: String,
    /// Atlassian `accountId` of the user. Exactly one of `account_id` /
    /// `group` must be set.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Group ID or name; a name is looked up to find the group's ID (see
    /// `confluence_group_search`). Exactly one of `account_id` / `group` must
    /// be set.
    #[serde(default)]
    pub group: Option<String>,
    /// When true, make the reads the grant makes and return the requests it
    /// would send, in order, without granting anything. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_restriction_revoke` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceRestrictionRevokeParams {
    /// ID of a Confluence page, blog post, folder or other content.
    pub content_id: String,
    /// Operation the restriction applies to — `"read"` or `"update"`.
    pub operation: String,
    /// Atlassian `accountId` of the user. Exactly one of `account_id` /
    /// `group` must be set.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Group ID or name; a name is looked up to find the group's ID (see
    /// `confluence_group_search`). Exactly one of `account_id` / `group` must
    /// be set.
    #[serde(default)]
    pub group: Option<String>,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read whether the restriction is in place and return the
    /// would-be request (`outcome`, method, path), or say there is nothing to
    /// revoke, without revoking it (and without requiring `confirm`). Defaults
    /// to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_access_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAccessGetParams {
    /// ID of a page, blog post, folder, whiteboard or database.
    pub content_id: String,
}

/// Parameters for the `confluence_permissions` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePermissionsParams {
    /// ID of a Confluence page, blog post, folder, whiteboard, database, or
    /// Smart Link. Give either `content_id` or `space`, not both.
    #[serde(default)]
    pub content_id: Option<String>,
    /// Confluence space key or numeric ID (e.g., `ENG`). Give either
    /// `content_id` or `space`, not both.
    #[serde(default)]
    pub space: Option<String>,
    /// Optional list of operations to test (`<operation>` or
    /// `<operation>:<target_type>`, e.g. `["update", "delete"]` or
    /// `["create:page"]`). When provided, `checks` and `all_allowed` are
    /// returned alongside `operations`.
    #[serde(default)]
    pub operations: Option<Vec<String>>,
}

/// Parameters for the `confluence_access_set` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAccessSetParams {
    /// ID of a page, blog post, folder, whiteboard or database.
    pub content_id: String,
    /// The general access to set — `"open"`, `"edit-restricted"` or
    /// `"view-restricted"`.
    pub general_access: String,
    /// Must be `true` to confirm this change of who may reach the content;
    /// without it the tool refuses. Not needed with `dry_run`. Defaults to
    /// `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the general access and return the would-be request
    /// (`outcome`, method, path, body), or say there is nothing to change,
    /// without changing it (and without requiring `confirm`). Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_access_grant` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAccessGrantParams {
    /// ID of a page, blog post, folder, whiteboard or database.
    pub content_id: String,
    /// What the user or group may do — `"read"` (view) or `"update"` (view
    /// and edit).
    pub operation: String,
    /// Atlassian `accountId` of the user. Exactly one of `account_id` /
    /// `group` must be set.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Group ID or name; a name is looked up to find the group's ID (see
    /// `confluence_group_search`). Exactly one of `account_id` / `group` must
    /// be set.
    #[serde(default)]
    pub group: Option<String>,
}

/// Parameters for the `confluence_access_revoke` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAccessRevokeParams {
    /// ID of a page, blog post, folder, whiteboard or database.
    pub content_id: String,
    /// Atlassian `accountId` of the user. Exactly one of `account_id` /
    /// `group` must be set.
    #[serde(default)]
    pub account_id: Option<String>,
    /// Group ID or name; a name is looked up to find the group's ID (see
    /// `confluence_group_search`). Exactly one of `account_id` / `group` must
    /// be set.
    #[serde(default)]
    pub group: Option<String>,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read how the user or group is listed and return the
    /// would-be request (`outcome`, method, path), or say there is nothing to
    /// remove, without removing it (and without requiring `confirm`). Defaults
    /// to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_download` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceDownloadParams {
    /// Root page or folder ID to download from, or a blog post ID with
    /// `blog: true`. Either this or `space` must be set.
    #[serde(default)]
    pub id: Option<String>,
    /// The `id` is a blog post's, which is downloaded on its own (a blog post
    /// has no children). Cannot be combined with `space`. Defaults to `false`.
    #[serde(default)]
    pub blog: bool,
    /// Space key to download from — every top-level page becomes a root.
    #[serde(default)]
    pub space: Option<String>,
    /// Target directory for downloaded files. A leading `~` names the home
    /// directory and a relative path resolves against the server's working
    /// directory. Defaults to a fresh temp directory, which is left in place;
    /// the summary reports the absolute path used.
    #[serde(default)]
    pub output_dir: Option<String>,
    /// Only download pages whose title contains this substring (case-insensitive).
    #[serde(default)]
    pub title_filter: Option<String>,
    /// Maximum number of concurrent fetches, at least 1. Defaults to 8.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Maximum tree depth. 0 = unlimited (default).
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Output format: `"jfm"` (default), `"adf"`, or `"html"` for pages to
    /// open in a browser, with an `index.html` listing them. HTML is a
    /// read-only export of what each page shows; with `include_attachments`
    /// its attached raster images (not SVG) work offline.
    #[serde(default)]
    pub format: Option<String>,
    /// Also download each page's attachment binaries into an `attachments/`
    /// subdirectory beside its content file. Defaults to false.
    #[serde(default)]
    pub include_attachments: Option<bool>,
    /// What to do when a page or attachment file already exists in
    /// `output_dir`: `"backup"` (default) copies it under `.backups/` before
    /// replacing it, `"skip"` leaves it, `"overwrite"` replaces it.
    #[serde(default)]
    pub on_conflict: Option<String>,
    /// Skip each page whose files an earlier download into `output_dir` left
    /// where this one would put them, as its `manifest.json` records, and
    /// restore those that were deleted. A skipped page is not read again, so
    /// changes made to it on the site since are not fetched. Needs
    /// `output_dir`. Defaults to `false`.
    #[serde(default)]
    pub resume: bool,
}

/// Parameters for the `confluence_children` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceChildrenParams {
    /// Page or folder ID whose children should be listed. Omit when using
    /// `space`.
    #[serde(default)]
    pub id: Option<String>,
    /// Space key (mutually exclusive with `id`): list top-level pages in
    /// the space.
    #[serde(default)]
    pub space: Option<String>,
    /// Recursively fetch descendants.
    #[serde(default)]
    pub recursive: Option<bool>,
    /// Maximum tree depth when `recursive` is set (0 = unlimited).
    #[serde(default)]
    pub max_depth: Option<u32>,
}

/// Parameters for the `confluence_history` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceHistoryParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// Filter to versions at or after this point. Accepts a numeric version
    /// number (e.g. `"5"`) or an ISO 8601 date or timestamp (e.g.
    /// `"2026-01-01T00:00:00Z"`). Without an offset it is UTC; a date alone is
    /// its midnight.
    #[serde(default)]
    pub since: Option<String>,
    /// Maximum number of versions to return. `0` means unlimited. Defaults
    /// to 20.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_comment_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentListParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// Which kind of comments to include: `"footer"`, `"inline"`, or
    /// `"all"` (the default — both, merged and sorted by creation time).
    #[serde(default)]
    pub kind: Option<String>,
    /// Maximum number of comments to return (0 = unlimited).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Body format — `"jfm"` (default) renders each comment's `body` as JFM
    /// markdown; `"adf"` returns the raw ADF JSON as `body_adf`; `"storage"`,
    /// on Confluence Server and Data Center, returns it as it is, as
    /// `body_storage`, replies included.
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `confluence_comment_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentAddParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// Markdown content of the comment body. Converted to ADF before posting;
    /// the frontmatter of a whole JFM document is dropped. Mutually exclusive
    /// with `content_path`; exactly one is required.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the comment body from, instead of
    /// `content`. Prefer this when the body is already on disk. Mutually
    /// exclusive with `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a comment is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the page and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`.
    #[serde(default)]
    pub upload_images: bool,
    /// `"jfm"` (the default) reads `content` as JFM markdown. `"storage"`, on
    /// Confluence Server and Data Center, sends it as it is, as the comment's
    /// storage format. Any other value is refused.
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `confluence_comment_add_inline` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentAddInlineParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// Markdown content of the comment body. Converted to ADF before posting;
    /// the frontmatter of a whole JFM document is dropped. Mutually exclusive
    /// with `content_path`; exactly one is required.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the comment body from, instead of
    /// `content`. Prefer this when the body is already on disk. Mutually
    /// exclusive with `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Exact text on the page or blog post that the comment should anchor
    /// to. Text from neighbouring blocks is joined with nothing between.
    pub anchor_text: String,
    /// 1-based occurrence to anchor to when `anchor_text` appears more than
    /// once on the page, not counting code blocks, which cannot hold comments.
    /// Required for ambiguous anchors; rejected if out of range.
    #[serde(default)]
    pub match_index: Option<usize>,
    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a comment is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the page and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`.
    #[serde(default)]
    pub upload_images: bool,
}

/// Parameters for the `confluence_comment_replies` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentRepliesParams {
    /// Parent comment ID.
    pub comment_id: String,
    /// `"footer"` or `"inline"` — Confluence stores reply chains on a
    /// kind-specific endpoint, so the caller must commit to one.
    pub kind: String,
    /// Levels of footer replies to list (0 = every level, the default; 1 =
    /// direct replies only). Listing a reply's own replies costs a request per
    /// reply. Inline threads have one level.
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Maximum number of replies to return (0 = unlimited).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Body format — `"jfm"` (default) renders each reply's `body` as JFM
    /// markdown; `"adf"` returns the raw ADF JSON as `body_adf`.
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `confluence_comment_reply` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentReplyParams {
    /// ID of the comment to reply to (from `confluence_comment_list` or
    /// `confluence_comment_replies`).
    pub comment_id: String,
    /// `"footer"` or `"inline"`: the kind of the comment replied to. The v2
    /// API uses separate endpoints.
    pub kind: String,
    /// Markdown content of the reply. Converted to ADF before posting; the
    /// frontmatter of a whole JFM document is dropped. Mutually exclusive with
    /// `content_path`; exactly one is required.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the reply from, instead of `content`.
    /// Mutually exclusive with `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a reply is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// ID of the page (or blog post) the comment is on. Needed only to embed
    /// images (`attachment:` references or `upload_images`), which resolve
    /// against that page's attachments. Another ID is then refused, with
    /// nothing uploaded. For a comment on an attachment, give the page that
    /// holds the attachment.
    #[serde(default)]
    pub page_id: Option<String>,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the page and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`.
    #[serde(default)]
    pub upload_images: bool,
    /// `"jfm"` (the default) reads `content` as JFM markdown. `"storage"`, on
    /// Confluence Server and Data Center, sends it as it is, as the comment's
    /// storage format. Any other value is refused.
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `confluence_comment_audit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentAuditParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
}

/// Parameters for the `confluence_comment_reanchor` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentReanchorParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// The inline comment ID to re-anchor.
    pub comment_id: String,
    /// Exact text on the current page or blog post to move the comment's
    /// anchor to.
    pub anchor_text: String,
    /// 1-based occurrence to anchor to when `anchor_text` appears more than
    /// once on the page or blog post. Required for ambiguous anchors; rejected
    /// if out of range.
    #[serde(default)]
    pub match_index: Option<usize>,
    /// Re-anchors even though the draft in the Confluence editor differs from
    /// the page or blog post, discarding unpublished changes it may hold.
    /// Without it such a re-anchor (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// When true, validate and return what would change without writing the
    /// page or blog post. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_comment_edit` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentEditParams {
    /// Comment ID to edit (from `confluence_comment_list`).
    pub comment_id: String,
    /// `"footer"` or `"inline"` — the v2 API uses separate endpoints.
    pub kind: String,
    /// New markdown body. Converted to ADF; the frontmatter of a whole JFM
    /// document is dropped. Mutually exclusive with `content_path`; exactly one
    /// is required.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the new body from, instead of
    /// `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// The `version` of the comment the new body was written from (from
    /// `confluence_comment_list`). The edit fails if the comment has changed
    /// since; without it, the current body is replaced.
    #[serde(default)]
    pub expected_version: Option<u32>,
    /// Edits with a body holding media whose attachment Confluence cannot
    /// find (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, unlinking them. Without it such an edit is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// ID of the page (or blog post) the comment is on. Needed only to embed
    /// images (`attachment:` references or `upload_images`), which resolve
    /// against that page's attachments. Another ID is then refused, with
    /// nothing uploaded. For a comment on an attachment, give the page that
    /// holds the attachment.
    #[serde(default)]
    pub page_id: Option<String>,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the page and embeds them, reusing an attachment of
    /// the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`.
    #[serde(default)]
    pub upload_images: bool,
    /// `"jfm"` (the default) reads `content` as JFM markdown. `"storage"`, on
    /// Confluence Server and Data Center, sends it as it is, as the comment's
    /// storage format. Any other value is refused.
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the `confluence_comment_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentDeleteParams {
    /// Comment ID to delete (from `confluence_comment_list`).
    pub comment_id: String,
    /// `"footer"` or `"inline"` — the v2 API uses separate endpoints.
    pub kind: String,
    /// Delete a comment that has replies, which is otherwise refused. Cloud
    /// keeps the replies: those of a footer comment move up a level, to the
    /// comment it replied to or to the top, and those of an inline comment
    /// become separate inline comments anchored to no text. On Server and Data
    /// Center they may be deleted too. Defaults to `false`.
    #[serde(default)]
    pub orphan_replies: bool,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the comment and its replies and return what would be
    /// deleted (`outcome`, method, path), or fail as the delete would, without
    /// deleting anything (and without requiring `confirm`). Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_comment_resolve` / `confluence_comment_reopen`
/// tools (inline comments only).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCommentResolveParams {
    /// Inline comment ID (from `confluence_comment_list`).
    pub comment_id: String,
}

/// Parameters for the `confluence_label_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceLabelListParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
    /// Maximum number of labels to return (0 = unlimited).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for the `confluence_label_add` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceLabelAddParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
    /// Labels to add. A label cannot contain a space or a comma
    /// (Confluence would split it), any of `! # & ( ) * . : ; < > ? @ [ ] ^`,
    /// NUL, or other whitespace, and cannot be longer than 255 characters
    /// (one outside the Basic Multilingual Plane, such as an emoji, counts as
    /// two); such labels are refused before anything is sent.
    pub labels: Vec<String>,
}

/// Parameters for the `confluence_label_remove` tool.
///
/// `confirm` must be `true` for the removal to proceed. This is the
/// MCP-side guard for a destructive operation; the assistant must
/// explicitly opt in.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceLabelRemoveParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
    /// Labels to remove.
    pub labels: Vec<String>,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the labels and return what would be removed (`outcome`
    /// and `requests`), or say none of them is there, without removing any (and
    /// without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_user_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceUserSearchParams {
    /// Search text; matches display names, not email addresses. Must not be
    /// empty.
    pub query: String,
    /// Maximum number of results (0 = unlimited). Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_group_search` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceGroupSearchParams {
    /// Text to match anywhere in a group name, ignoring case. Omitted or
    /// empty lists every group.
    #[serde(default)]
    pub query: Option<String>,
    /// Maximum number of results (0 = unlimited). Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_user_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceUserGetParams {
    /// One or more Atlassian account IDs to resolve
    /// (e.g. `557058:00ce7e71-9edc-47da-a0c6-f796533ae2cd`). On Server and
    /// Data Center, user names, or `key:` followed by a user key.
    pub account_ids: Vec<String>,
}

/// Parameters for the `confluence_attachment_upload` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentUploadParams {
    /// Confluence page ID to attach the file to.
    pub page_id: String,
    /// Local filesystem path to the file to upload. A leading `~` names the
    /// home directory and a relative path resolves against the server's
    /// working directory. Streamed from disk (never fully buffered in memory).
    pub file_path: String,
    /// Override the filename used in Confluence (defaults to the local
    /// basename). A name the page already has, in any case, is refused: use
    /// `confluence_attachment_update` to add a version.
    #[serde(default)]
    pub filename: Option<String>,
    /// Optional version comment recorded with the upload.
    #[serde(default)]
    pub comment: Option<String>,
    /// Marks the upload as a minor edit. Defaults to false.
    #[serde(default)]
    pub minor_edit: Option<bool>,
}

/// Parameters for the `confluence_attachment_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentUpdateParams {
    /// Confluence page ID the attachment lives on.
    pub page_id: String,
    /// Attachment ID to update (from `confluence_attachment_list`). One in the
    /// trash is refused.
    pub attachment_id: String,
    /// Local filesystem path whose contents become the new version. A leading
    /// `~` names the home directory and a relative path resolves against the
    /// server's working directory. Streamed from disk (never fully buffered in
    /// memory).
    pub file_path: String,
    /// Renames the attachment. Without it the attachment keeps its current
    /// name, whatever the local file is called. A name already used by another
    /// attachment on the page is refused.
    #[serde(default)]
    pub filename: Option<String>,
    /// Comment recorded with the new version, shown as the attachment's
    /// description. Without it the current one is kept; `""` clears it.
    #[serde(default)]
    pub comment: Option<String>,
    /// Marks the new version as a minor edit. Defaults to false.
    #[serde(default)]
    pub minor_edit: Option<bool>,
}

/// Parameters for the `confluence_attachment_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentListParams {
    /// Confluence page ID.
    pub page_id: String,
    /// Pagination cursor (use `next_cursor` from a previous call).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum number of attachments per page (1-250), 0 for every attachment.
    /// Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_attachment_download` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentDownloadParams {
    /// Attachment ID (from `confluence_attachment_list`).
    pub attachment_id: String,
    /// Destination path on the MCP server's filesystem. A leading `~` names
    /// the home directory and a relative path resolves against the server's
    /// working directory. If omitted, the file is written to a fresh temp
    /// directory. The result gives the absolute path written, so the
    /// assistant can read it via the filesystem tool. If this names an
    /// existing directory, the file is written inside it under the
    /// attachment's filename.
    #[serde(default)]
    pub output_path: Option<String>,
    /// Replaces the destination file if it already exists. Without it the
    /// download is refused. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `confluence_attachment_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentDeleteParams {
    /// Attachment ID.
    pub attachment_id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Delete the attachment permanently instead of moving it to the trash
    /// (requires space admin): one not yet in the trash is moved there, then
    /// purged. An attachment already in the trash is refused without it.
    /// Defaults to false.
    #[serde(default)]
    pub purge: Option<bool>,
    /// When true, read the attachment and return what the delete would do
    /// (`outcome` and `requests`), or fail as the delete would, without
    /// deleting anything (and without requiring `confirm`). Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_attachment_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceAttachmentRestoreParams {
    /// Attachment ID of an attachment in the trash.
    pub attachment_id: String,
    /// Makes the restore's checks (the attachment is trashed, and no other
    /// current attachment on its owning content holds its filename) and
    /// returns the request that would be sent (method, path, body) without
    /// restoring anything. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_space_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpaceListParams {
    /// Filter to specific space keys. Combined with `type`/`status` as AND.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// Filter by space type. Common values: `global`, `personal`,
    /// `collaboration`, `knowledge_base`, `onboarding`. Passed through to
    /// Confluence verbatim.
    #[serde(default)]
    pub r#type: Option<String>,
    /// Filter by space status. Common values: `current`, `archived`.
    /// Passed through to Confluence verbatim.
    #[serde(default)]
    pub status: Option<String>,
    /// Pagination cursor (use `next_cursor` from a previous call).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum number of spaces per page (1-250), 0 for every space. Defaults
    /// to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_space_pages` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpacePagesParams {
    /// Space key whose pages to enumerate (e.g. `ENG`).
    pub space: String,
    /// Filter by page status: `current`, `archived`, `trashed` or `deleted`.
    /// Passed through to the Confluence Cloud API, which cannot list drafts.
    /// Confluence Server/Data Center list only current pages, and refuse any
    /// other status.
    #[serde(default)]
    pub status: Option<String>,
    /// Sort order. Common values: `id`, `-id`, `title`, `-title`,
    /// `created-date`, `-created-date`, `modified-date`, `-modified-date`.
    /// Passed through to the Confluence Cloud API verbatim. Confluence
    /// Server/Data Center cannot sort, and refuse it.
    #[serde(default)]
    pub sort: Option<String>,
    /// Pagination cursor (use `next_cursor` from a previous call).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum number of pages per response (1-250), 0 for every page.
    /// Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_task_list` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTaskListParams {
    /// Only tasks with this status: `incomplete` or `complete`.
    #[serde(default)]
    pub status: Option<String>,
    /// Only tasks assigned to this account ID, or `me` for the caller.
    #[serde(default)]
    pub assignee: Option<String>,
    /// Only tasks created by this account ID, or `me`.
    #[serde(default)]
    pub created_by: Option<String>,
    /// Only tasks completed by this account ID, or `me`.
    #[serde(default)]
    pub completed_by: Option<String>,
    /// Only tasks in the space with this key (e.g. `ENG`).
    #[serde(default)]
    pub space: Option<String>,
    /// Only tasks on this page ID.
    #[serde(default)]
    pub page_id: Option<String>,
    /// Only tasks on this blog post ID.
    #[serde(default)]
    pub blog_post_id: Option<String>,
    /// Only tasks due at or after this ISO 8601 date or timestamp.
    #[serde(default)]
    pub due_from: Option<String>,
    /// Only tasks due at or before this ISO 8601 date (the whole UTC day) or
    /// timestamp.
    #[serde(default)]
    pub due_to: Option<String>,
    /// Only tasks created at or after this ISO 8601 date or timestamp.
    #[serde(default)]
    pub created_from: Option<String>,
    /// Only tasks created at or before this ISO 8601 date (the whole UTC day)
    /// or timestamp.
    #[serde(default)]
    pub created_to: Option<String>,
    /// Only tasks completed at or after this ISO 8601 date or timestamp.
    #[serde(default)]
    pub completed_from: Option<String>,
    /// Only tasks completed at or before this ISO 8601 date (the whole UTC
    /// day) or timestamp.
    #[serde(default)]
    pub completed_to: Option<String>,
    /// Pagination cursor (use `next_cursor` from a previous call).
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum number of tasks per response (1-250), 0 for every task.
    /// Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_task_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTaskGetParams {
    /// Task ID (the `id` from `confluence_task_list`).
    pub task_id: String,
}

/// Parameters for the `confluence_task_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceTaskUpdateParams {
    /// Task ID (the `id` from `confluence_task_list`).
    pub task_id: String,
    /// The new status: `complete` or `incomplete` (reopen).
    pub status: String,
}

/// Parameters for the `confluence_folder_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceFolderCreateParams {
    /// Key of the space to create the folder in (e.g. `ENG`).
    pub space_key: String,
    /// Folder title (e.g. `Release notes`). Must not be blank, nor held by
    /// another folder of the space (ignoring case), as Confluence refuses
    /// that.
    pub title: String,
    /// ID of the page or folder to create the folder under (e.g. `12345678`).
    /// Omitted, Confluence puts the folder under the space's home page.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Makes the create's checks (the title, the space, the folders that may
    /// hold the title, the parent) and returns the request that would be sent
    /// (method, path, body) without creating the folder. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_folder_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceFolderGetParams {
    /// Folder ID (e.g. `12345678`), as `confluence_children` lists it with
    /// `type: folder`. A page's ID is not a folder's.
    pub id: String,
}

/// Parameters for the `confluence_folder_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceFolderDeleteParams {
    /// Folder ID (e.g. `12345678`).
    pub id: String,
    /// Must be `true` to confirm this destructive operation. Not needed with
    /// `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Reads the folder and returns what the delete would do, and the request
    /// it would send, without deleting anything; fails where the delete would
    /// be refused. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_folder_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceFolderRestoreParams {
    /// Folder ID (e.g. `12345678`) of a folder in the trash.
    pub id: String,
    /// Makes the restore's checks (the folder is trashed, and no other folder
    /// of the space holds its title) and returns the request that would be
    /// sent (method, path, body) without restoring anything. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_compare` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCompareParams {
    /// Confluence page ID, or blog post ID with `blog: true`.
    pub id: String,
    /// The ID is a blog post's. Defaults to `false` (a page).
    #[serde(default)]
    pub blog: bool,
    /// `from` version reference. Accepts `"latest"`, `"previous"`,
    /// `"v-N"` (e.g. `"v-2"`), a numeric version, or an ISO 8601 date or
    /// timestamp, meaning the latest version at or before it (UTC unless it has
    /// an offset; a date alone is its midnight). Defaults to `"previous"`.
    #[serde(default)]
    pub from: Option<String>,
    /// `to` version reference. Same accepted forms as `from`. Defaults to
    /// `"latest"`.
    #[serde(default)]
    pub to: Option<String>,
    /// Detail level: `"summary"`, `"outline"` (default), or `"full"`.
    #[serde(default)]
    pub detail: Option<String>,
    /// Top-level fields to include. Comma-separated. Accepted values:
    /// `"body"`, `"title"`, `"metadata"`. Defaults to
    /// `"body,title,metadata"`. Labels have no history to compare. The
    /// `summary` counts the body's changes, so without `"body"` they are zero;
    /// a changed title is reported in `title_change`.
    #[serde(default)]
    pub include: Option<String>,
    /// Collapse runs of whitespace before diffing. Defaults to `true`.
    #[serde(default)]
    pub ignore_whitespace: Option<bool>,
    /// Drop section deltas with fewer than this many characters of total
    /// changed text. `0` (default) disables the filter.
    #[serde(default)]
    pub min_change_chars: Option<u32>,
    /// Restrict to sections whose path matches one of the given strings.
    #[serde(default)]
    pub filter_sections: Option<Vec<String>>,
    /// Output budget in bytes. Defaults to ~16 KiB (≈4000 tokens).
    #[serde(default)]
    pub budget: Option<usize>,
}

/// Parameters for the `confluence_compare_section` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceCompareSectionParams {
    /// Cursor returned by an outline-mode `confluence_compare` call. The
    /// cursor encodes the page or blog post ID and version pair, so this tool
    /// is stateless across calls.
    pub cursor: String,
    /// Output text format: `"unified"` (default), `"side_by_side"`, or
    /// `"markdown_inline"`.
    #[serde(default)]
    pub format: Option<String>,
}

// ── Output summaries ────────────────────────────────────────────────

/// Manifest summary returned by `confluence_download`.
#[derive(Debug, Serialize)]
struct DownloadSummary {
    output_dir: String,
    page_count: usize,
    /// How many of `pages` `resume` skipped; only for a `resume`. Ahead of
    /// `pages`, so that the response size cap leaves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_by_resume: Option<usize>,
    /// The page to open in a browser; only for an HTML export. Ahead of
    /// `pages`, as above.
    #[serde(skip_serializing_if = "Option::is_none")]
    contents: Option<String>,
    /// The images an HTML export shows as a link or a name, having no file of
    /// them.
    #[serde(skip_serializing_if = "Option::is_none")]
    images_not_exported: Option<usize>,
    pages: Vec<DownloadSummaryEntry>,
    /// What became of the old files of pages put in another directory.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    old_copies: Vec<OldCopy>,
}

#[derive(Debug, Serialize)]
struct DownloadSummaryEntry {
    id: String,
    title: String,
    path: String,
    /// `resume` found the page's files and did not read it again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    skipped_by_resume: bool,
}

/// A children-tree entry returned by `confluence_children`.
///
/// Mirrors the CLI output shape (see
/// `crate::cli::atlassian::confluence::children::ChildrenEntry`) so that
/// downstream consumers see a stable schema.
#[derive(Debug, Clone, Serialize)]
pub struct ChildrenEntry {
    /// Content ID.
    pub id: String,
    /// Content type when it is not a page, e.g. `folder` or `whiteboard`.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Page title.
    pub title: String,
    /// Page status (e.g. "current", "draft"); empty when unknown.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// Parent page ID, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Space key, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Nested children (populated when `recursive` is set).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

impl From<ChildPage> for ChildrenEntry {
    fn from(p: ChildPage) -> Self {
        Self {
            id: p.id,
            content_type: (p.content_type != PAGE_CONTENT_TYPE).then_some(p.content_type),
            title: p.title,
            status: p.status,
            parent_id: p.parent_id,
            space_key: p.space_key,
            children: Vec::new(),
        }
    }
}

/// Envelope for a mutation's YAML response.
#[derive(Debug, Serialize)]
struct MutationResult<'a> {
    ok: bool,
    message: String,
    /// Page ID the mutation targeted.
    id: &'a str,
    /// Labels touched by the mutation (empty for comment operations).
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    labels: &'a [String],
}

/// YAML response of the `confluence_label_add` tool.
#[derive(Debug, Serialize)]
struct LabelAddResult<'a> {
    ok: bool,
    message: String,
    /// Page or blog post ID the labels were added to.
    id: &'a str,
    /// Labels added; empty when the content had them all.
    labels: &'a [String],
    /// Labels the content already had, so were not added.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    already_present: &'a [String],
}

/// YAML response of the `confluence_comment_add` and
/// `confluence_comment_add_inline` tools.
#[derive(Debug, Serialize)]
struct CommentAddResult<'a> {
    ok: bool,
    message: String,
    /// Page ID the comment was added to.
    id: &'a str,
    /// The new comment's ID; absent when Confluence's response did not name
    /// it, although the comment was added.
    #[serde(skip_serializing_if = "Option::is_none")]
    comment_id: Option<&'a str>,
    /// `footer` or `inline`.
    kind: CommentKind,
}

/// YAML response of the `confluence_comment_reply` tool.
#[derive(Debug, Serialize)]
struct CommentReplyResult<'a> {
    ok: bool,
    message: String,
    /// The new comment's ID; absent when Confluence's response did not name
    /// it, although the reply was posted.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    /// `footer` or `inline`.
    kind: CommentKind,
    /// The comment the reply was attached to: the thread's first comment when
    /// the comment named was itself a reply.
    parent_comment_id: &'a str,
    /// Where the reply landed, when that needs saying.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Parses a `format` param (`"jfm"`/`"adf"`, case-insensitive).
pub(super) fn parse_format(raw: Option<&str>) -> Result<ContentFormat> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("jfm") => Ok(ContentFormat::Jfm),
        Some("adf") => Ok(ContentFormat::Adf),
        Some(other) => anyhow::bail!("Invalid format \"{other}\": must be \"jfm\" or \"adf\""),
    }
}

/// Parses the `format` param of `confluence_download`, which also takes
/// `"html"`.
fn parse_download_format(raw: Option<&str>) -> Result<DownloadFormat> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("html") => Ok(DownloadFormat::Html),
        Some(other) if !matches!(other, "jfm" | "adf") => {
            anyhow::bail!("Invalid format \"{other}\": must be \"jfm\", \"adf\" or \"html\"")
        }
        _ => parse_format(raw).map(DownloadFormat::from),
    }
}

/// What a read tool returns of a page or blog post.
#[derive(Debug, Clone)]
pub(super) enum ReadAs {
    /// Its source, which a write takes back.
    Source(ContentFormat),
    /// One section of its source, which only a section edit takes back.
    Section(SectionSelector),
    /// It as it shows, with its macros expanded: read-only. Jira issues are
    /// filled in only with `jira`, which the server's tool selection gives
    /// ([`reads_jira`]).
    Rendered { jira: bool },
    /// Confluence XHTML storage format: read-only.
    Storage,
}

impl From<ContentFormat> for ReadAs {
    fn from(format: ContentFormat) -> Self {
        Self::Source(format)
    }
}

/// Parses a read tool's `format` and `rendered` params, which exclude each
/// other.
pub(super) fn parse_read_as(
    format: Option<&str>,
    rendered: Option<bool>,
    jira: bool,
) -> Result<ReadAs> {
    if rendered != Some(true) {
        return match format.map(str::to_ascii_lowercase).as_deref() {
            None | Some("jfm") => Ok(ReadAs::Source(ContentFormat::Jfm)),
            Some("adf") => Ok(ReadAs::Source(ContentFormat::Adf)),
            Some("storage") => Ok(ReadAs::Storage),
            Some(other) => {
                anyhow::bail!("Invalid format \"{other}\": must be \"jfm\", \"adf\" or \"storage\"")
            }
        };
    }
    if format.is_some() {
        anyhow::bail!("`rendered` cannot be combined with `format`: it is always markdown");
    }
    Ok(ReadAs::Rendered { jira })
}

/// Whether a read may look up the Jira issues a page shows: only on a server
/// that exposes `jira_read`, as for a `jira://` resource.
pub(super) fn reads_jira(access: &ToolAccess) -> bool {
    access.refusal("jira_read").is_none()
}

/// What a read tool returns for its `format`, `rendered` and `section`
/// params: `section` excludes `rendered`, `format: "adf"` and `format: "storage"`.
pub(super) fn read_as_of(
    format: Option<&str>,
    rendered: Option<bool>,
    section: &SectionReadParams,
    access: &ToolAccess,
) -> Result<ReadAs> {
    let read_as = parse_read_as(format, rendered, reads_jira(access))?;
    let Some(selector) = section.selector()? else {
        return Ok(read_as);
    };
    match read_as {
        ReadAs::Rendered { .. } => anyhow::bail!(
            "`section` cannot be combined with `rendered`: it returns the source of a section"
        ),
        ReadAs::Storage => anyhow::bail!(
            "`section` cannot be combined with `format: \"storage\"`: it returns the JFM source of a section"
        ),
        ReadAs::Source(ContentFormat::Adf) => anyhow::bail!(SECTION_NOT_ADF),
        ReadAs::Source(ContentFormat::Jfm) | ReadAs::Section(_) => Ok(ReadAs::Section(selector)),
    }
}

/// The answer of an inline read. A source document goes back whole, since a
/// write of part of it would delete the rest, as does a section, since an edit
/// of it would delete the rest of the section. A rendered view or storage body
/// is never written back, so it takes the usual response cap.
pub(super) fn read_result(read_as: &ReadAs, text: String) -> CallToolResult {
    match read_as {
        ReadAs::Source(_) | ReadAs::Section(_) => whole_document_result(text),
        ReadAs::Rendered { .. } | ReadAs::Storage => build_truncated_result(text),
    }
}

/// [`read_result`], or the answer of a body in storage format with its note.
pub(super) fn noted_read_result(
    read_as: &ReadAs,
    text: String,
    note: Option<String>,
) -> CallToolResult {
    match note {
        Some(note) => confluence_storage::read_result(text, note),
        None => read_result(read_as, text),
    }
}

/// Renders a [`ContentItem`] as either JFM markdown or pretty ADF JSON.
fn render_content_item(
    item: &ContentItem,
    format: ContentFormat,
    instance_url: &str,
) -> Result<String> {
    match format {
        ContentFormat::Jfm => {
            let doc = content_item_to_document(item, instance_url)?;
            doc.render()
        }
        ContentFormat::Adf => {
            let body = item.body_adf.clone().unwrap_or(serde_json::Value::Null);
            serde_json::to_string_pretty(&body).context("Failed to serialize ADF JSON")
        }
    }
}

/// Parses `content` into the body to write, with its frontmatter if any.
///
/// JFM input that opens with a `---` line is a document, checked against the
/// page it is written to. Other input is raw markdown: the caller already names
/// the page, so frontmatter is not required.
fn parse_page_content(content: &str, format: ContentFormat) -> Result<PageContent> {
    match format {
        ContentFormat::Jfm if opens_frontmatter(content) => PageContent::from_document(content),
        ContentFormat::Jfm => PageContent::from_markdown(strip_bom(content)),
        ContentFormat::Adf => PageContent::from_adf_json(content),
    }
}

/// Serializes search results as YAML for the tool response body.
fn serialize_search_results(
    results: &crate::atlassian::confluence_types::ConfluenceSearchResults,
) -> Result<String> {
    serde_norway::to_string(results).context("Failed to serialize search results")
}

/// Build the download summary from the pages `run_download` reports.
fn build_download_summary(
    output_dir: &std::path::Path,
    downloaded: Downloaded,
    resume: bool,
) -> Result<String> {
    let pages: Vec<DownloadSummaryEntry> = downloaded
        .pages
        .into_iter()
        .map(|(id, entry)| DownloadSummaryEntry {
            skipped_by_resume: downloaded.resumed.contains(&id),
            id,
            title: entry.title,
            path: entry.path,
        })
        .collect();

    let summary = DownloadSummary {
        output_dir: output_dir.to_string_lossy().to_string(),
        page_count: pages.len(),
        skipped_by_resume: resume.then_some(downloaded.resumed.len()),
        contents: downloaded
            .contents
            .map(|path| path.to_string_lossy().into_owned()),
        images_not_exported: (downloaded.images_left_out > 0).then_some(downloaded.images_left_out),
        pages,
        old_copies: downloaded.old_copies,
    };
    serde_norway::to_string(&summary).context("Failed to serialize download summary")
}

/// Resolves the download output directory to an absolute path with
/// [`resolve_local_path`] and creates it, or creates a temp directory when
/// omitted. That directory holds the result, so it is never removed.
fn resolve_output_dir(requested: Option<String>) -> Result<PathBuf> {
    if let Some(raw) = requested {
        let path = resolve_local_path(&raw, "output_dir")?;
        std::fs::create_dir_all(&path)
            .with_context(|| format!("Failed to create output dir {}", path.display()))?;
        Ok(path)
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("jiraiya-confluence-download-")
            .tempdir()
            .context("Failed to create download tempdir")?;
        Ok(tmp.keep())
    }
}

/// Parses the `on_conflict` parameter of `confluence_download`.
fn parse_on_conflict(raw: Option<&str>) -> Result<OnConflict> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("backup") => Ok(OnConflict::Backup),
        Some("skip") => Ok(OnConflict::Skip),
        Some("overwrite") => Ok(OnConflict::Overwrite),
        Some(other) => anyhow::bail!(
            "Invalid on_conflict \"{other}\": must be \"backup\", \"skip\" or \"overwrite\""
        ),
    }
}

// ── Children / comment / label / user-search helpers ───────────────

/// Builds the YAML output for the `confluence_history` tool.
///
/// Delegates to the CLI's `fetch_history` so MCP and CLI share a single
/// schema.
pub async fn fetch_history_yaml(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    since: Option<&str>,
    limit: u32,
) -> Result<String> {
    let history = crate::cli::atlassian::confluence::history::fetch_history(
        api,
        content_type,
        id,
        since,
        limit,
    )
    .await;
    let history = api
        .hint_content_type(history, content_type, id, BLOG_FLAG_MCP)
        .await?;
    to_yaml(&history)
}

/// Builds the YAML output for the `confluence_compare` tool. Delegates to
/// the CLI's `run_compare` so MCP and CLI share a single schema.
pub async fn fetch_compare_yaml(
    api: &ConfluenceApi,
    instance_url: &str,
    params: &ConfluenceCompareParams,
) -> Result<String> {
    use crate::atlassian::diff_format::DEFAULT_OUTPUT_BUDGET;
    use crate::cli::atlassian::confluence::compare::{
        run_compare, CompareCommand, DetailArg, VersionSelectors,
    };
    use crate::cli::atlassian::format::OutputFormat;

    // The tool's parameters, which its errors name.
    const COMPARE_PARAMS: VersionSelectors = VersionSelectors {
        from: "`from`",
        to: "`to`",
    };

    let detail = match params.detail.as_deref() {
        None | Some("outline") => DetailArg::Outline,
        Some("summary") => DetailArg::Summary,
        Some("full") => DetailArg::Full,
        Some(other) => anyhow::bail!(
            "Invalid detail \"{other}\"; expected \"summary\", \"outline\", or \"full\""
        ),
    };

    let cmd = CompareCommand {
        id: params.id.clone(),
        blog: params.blog,
        from: params
            .from
            .clone()
            .unwrap_or_else(|| "previous".to_string()),
        to: params.to.clone().unwrap_or_else(|| "latest".to_string()),
        detail,
        include: params
            .include
            .clone()
            .unwrap_or_else(|| "body,title,metadata".to_string()),
        ignore_whitespace: params.ignore_whitespace.unwrap_or(true),
        min_change_chars: params.min_change_chars.unwrap_or(0),
        filter_sections: params.filter_sections.clone().unwrap_or_default(),
        budget: params.budget.unwrap_or(DEFAULT_OUTPUT_BUDGET),
        output: OutputFormat::Yaml,
    };
    let out = api
        .hint_content_type(
            run_compare(api, instance_url, &cmd, COMPARE_PARAMS).await,
            ConfluenceContentType::from_blog_flag(cmd.blog),
            &cmd.id,
            BLOG_FLAG_MCP,
        )
        .await?;
    to_yaml(&out)
}

/// Builds the text output for the `confluence_compare_section` tool.
pub async fn fetch_compare_section_text(
    api: &ConfluenceApi,
    cursor: &str,
    format: Option<&str>,
) -> Result<String> {
    use crate::atlassian::diff_format::{Cursor, SectionFormat};
    use crate::cli::atlassian::confluence::compare::run_compare_section;

    let cur = Cursor::decode(cursor).context("Invalid cursor")?;
    let format = match format {
        None | Some("unified") => SectionFormat::Unified,
        Some("side_by_side") => SectionFormat::SideBySide,
        Some("markdown_inline") => SectionFormat::MarkdownInline,
        Some(other) => anyhow::bail!(
            "Invalid format \"{other}\"; expected \"unified\", \"side_by_side\", or \"markdown_inline\""
        ),
    };
    run_compare_section(api, &cur, format).await
}

/// Builds the YAML output for the `confluence_children` tool.
///
/// Either `id` or `space` must be set. When `recursive` is true,
/// descendants are fetched up to `max_depth` (0 = unlimited).
pub async fn fetch_children_yaml(
    api: &ConfluenceApi,
    id: Option<&str>,
    space: Option<&str>,
    recursive: bool,
    max_depth: u32,
) -> Result<String> {
    let space_key = space.map(ToString::to_string);
    let top = fetch_top_level(api, id, space).await?;
    let mut entries = to_entries(top, space_key.as_deref());

    if recursive {
        for entry in &mut entries {
            populate_descendants(api, entry, 1, max_depth, space_key.as_deref()).await?;
        }
    }

    to_yaml(&entries)
}

/// Fetches the top-level list for either a page id or a space key.
///
/// `id` takes precedence over `space`. Returns an error if neither is set.
async fn fetch_top_level(
    api: &ConfluenceApi,
    id: Option<&str>,
    space: Option<&str>,
) -> Result<Vec<ChildPage>> {
    if let Some(page_id) = id {
        return api.get_children(page_id).await;
    }
    let space_key = space.context("Provide either `id` or `space`")?;
    api.get_space_roots(space_key).await
}

/// Whether recursion should continue at the given depth.
fn should_recurse(depth: u32, max_depth: u32) -> bool {
    max_depth == 0 || depth < max_depth
}

/// Converts `ChildPage` values into `ChildrenEntry`, filling in a
/// missing `space_key` from the provided key when present.
fn to_entries(pages: Vec<ChildPage>, space_key: Option<&str>) -> Vec<ChildrenEntry> {
    let mut entries = Vec::with_capacity(pages.len());
    for mut page in pages {
        if page.space_key.is_none() {
            page.space_key = space_key.map(str::to_string);
        }
        entries.push(ChildrenEntry::from(page));
    }
    entries
}

/// Recursively fetches descendants and populates the `children` field.
fn populate_descendants<'a>(
    api: &'a ConfluenceApi,
    entry: &'a mut ChildrenEntry,
    depth: u32,
    max_depth: u32,
    space_key: Option<&'a str>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if !should_recurse(depth, max_depth) {
            return Ok(());
        }
        let content_type = entry.content_type.as_deref().unwrap_or(PAGE_CONTENT_TYPE);
        let children = api.get_children_of(&entry.id, content_type).await?;
        entry.children = to_entries(children, space_key);
        for child in &mut entry.children {
            populate_descendants(api, child, depth + 1, max_depth, space_key).await?;
        }
        Ok(())
    })
}

/// Which kind(s) of comments a list call should return.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CommentKindSelector {
    /// Footer comments only.
    Footer,
    /// Inline comments only.
    Inline,
    /// Both kinds, merged and sorted by creation time.
    All,
}

impl From<CommentKindSelector> for CommentKindFilter {
    fn from(kind: CommentKindSelector) -> Self {
        match kind {
            CommentKindSelector::Footer => Self::Footer,
            CommentKindSelector::Inline => Self::Inline,
            CommentKindSelector::All => Self::All,
        }
    }
}

impl CommentKindSelector {
    /// Parses the MCP `kind` string. `None` and `"all"` map to [`Self::All`].
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim) {
            None | Some("" | "all") => Ok(Self::All),
            Some("footer") => Ok(Self::Footer),
            Some("inline") => Ok(Self::Inline),
            Some(other) => {
                anyhow::bail!("`kind` must be \"footer\", \"inline\", or \"all\"; got {other:?}")
            }
        }
    }
}

/// Parses the MCP `kind` string for endpoints that don't accept `"all"`
/// (replies live on a kind-specific endpoint).
pub fn parse_comment_kind(raw: &str) -> Result<CommentKind> {
    match raw.trim() {
        "footer" => Ok(CommentKind::Footer),
        "inline" => Ok(CommentKind::Inline),
        other => anyhow::bail!("`kind` must be \"footer\" or \"inline\"; got {other:?}"),
    }
}

/// A listed Confluence comment with its body rendered as JFM markdown instead
/// of raw ADF. Returned by `confluence_comment_list` and
/// `confluence_comment_replies` when `format` is `"jfm"` (the default).
#[derive(Serialize)]
struct ConfluenceCommentJfmView<'a> {
    id: &'a str,
    author: &'a str,
    kind: CommentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_unrendered: Option<String>,
    created: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution_status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_marker_ref: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_original_selection: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_comment_id: Option<&'a str>,
}

/// Serializes Confluence comments as YAML in `format`: JFM markdown (`body`)
/// by default, or raw ADF (`body_adf`) when `format` is [`ContentFormat::Adf`].
///
/// Under JFM, a comment whose body cannot be parsed or converted omits `body`,
/// sets `body_unrendered`, and reports a warning through [`warnings::report`].
fn comments_to_yaml(comments: &[ConfluenceComment], format: ContentFormat) -> Result<String> {
    match format {
        ContentFormat::Adf => to_yaml(&comments),
        ContentFormat::Jfm => {
            let views: Vec<ConfluenceCommentJfmView<'_>> = comments
                .iter()
                .map(|comment| {
                    let (body, body_unrendered) =
                        match render_comment_body_jfm(comment.body_adf.as_ref()) {
                            Ok(body) => (body, None),
                            Err(err) => {
                                warnings::report(format!(
                                    "comment {} has a body that could not be rendered as JFM \
                                     ({err}); pass `format: \"adf\"` for the raw ADF",
                                    comment.id
                                ));
                                (
                                    None,
                                    Some(format!(
                                        "the comment body could not be rendered as JFM (pass \
                                         `format: \"adf\"` for the raw ADF): {err}"
                                    )),
                                )
                            }
                        };
                    ConfluenceCommentJfmView {
                        id: &comment.id,
                        author: &comment.author,
                        kind: comment.kind,
                        body,
                        body_unrendered,
                        created: &comment.created,
                        version: comment.version,
                        updated: comment.updated.as_deref(),
                        updated_by: comment.updated_by.as_deref(),
                        resolution_status: comment.resolution_status.as_deref(),
                        inline_marker_ref: comment.inline_marker_ref.as_deref(),
                        inline_original_selection: comment.inline_original_selection.as_deref(),
                        parent_comment_id: comment.parent_comment_id.as_deref(),
                    }
                })
                .collect();
            to_yaml(&views)
        }
    }
}

/// Builds the YAML output for the `confluence_comment_list` tool.
///
/// `limit` of 0 returns every comment; otherwise the list is truncated to
/// the requested size (matching the CLI `--limit` semantics). `format`
/// selects JFM `body` rendering (default) or raw `body_adf`.
pub async fn list_comments_yaml(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindSelector,
    limit: usize,
    format: ContentFormat,
) -> Result<String> {
    let kind = CommentKindFilter::from(kind);
    let comments = api
        .hint_content_type(
            fetch_comments(api, content_type, id, kind).await,
            content_type,
            id,
            BLOG_FLAG_MCP,
        )
        .await?;
    limited_comments_yaml(comments, limit, format)
}

/// Renders at most `limit` comments (0 for all) as YAML, led by a comment line
/// when some are left out.
fn limited_comments_yaml(
    mut comments: Vec<ConfluenceComment>,
    limit: usize,
    format: ContentFormat,
) -> Result<String> {
    let omitted = limit_comments(&mut comments, limit);
    let yaml = comments_to_yaml(&comments, format)?;
    Ok(match omitted {
        Some(omitted) => format!("# {omitted}; pass `limit: 0` for all of them.\n{yaml}"),
        None => yaml,
    })
}

/// Builds the YAML output for the `confluence_comment_replies` tool: the
/// replies `max_depth` levels deep (0 for all), each naming its parent.
/// `format` selects JFM `body` rendering (default) or raw `body_adf`.
pub async fn list_comment_replies_yaml(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    max_depth: u32,
    limit: usize,
    format: ContentFormat,
) -> Result<String> {
    let (replies, more) = api
        .get_comment_reply_tree(comment_id, kind, max_depth, limit)
        .await?;
    let yaml = comments_to_yaml(&replies, format)?;
    Ok(if more {
        format!(
            "# {}; pass `limit: 0` for all of them.\n{yaml}",
            replies_left_out(limit)
        )
    } else {
        yaml
    })
}

/// Refuses a comment `content` with images to embed and no `page_id` to embed
/// them in.
fn require_page_for_images(
    page_id: Option<&str>,
    content: &str,
    upload_images: bool,
) -> Result<()> {
    if page_id.is_none() && has_embeddable_images(content, upload_images) {
        anyhow::bail!(
            "Embedding images in a comment needs `page_id`, the page or blog post the comment \
             is on: its attachments are what `attachment:` names and where `upload_images` \
             uploads. Nothing was sent"
        );
    }
    Ok(())
}

/// Converts a comment body that `write` sends, refusing a blank one (see
/// [`check_comment_body`]) and one Confluence would refuse, and reporting what
/// it will drop or change in the body (see [`check_body`]). Media Confluence
/// cannot find is refused too, or warned of with `unlink_media` (see
/// [`check_comment_unknown_media`]).
fn comment_body(
    content: &str,
    write: CommentWrite<'_>,
    unlink_media: bool,
) -> Result<ValidatedAdfDocument> {
    let adf = body_to_validated_adf(content)?;
    check_comment_body(&adf, "`content`")?;
    check_body(&adf, LinkWrite::Comment)?;
    for warning in check_comment_unknown_media(&adf, write, on_unknown_media(unlink_media))? {
        warnings::report(warning);
    }
    Ok(adf)
}

/// Posts a footer comment to a Confluence page or blog post.
///
/// The markdown `content` is converted to ADF before posting.
pub async fn add_comment_result(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    content: &str,
    unlink_media: bool,
) -> Result<String> {
    let write = CommentWrite::Add(content_type, id);
    let adf = comment_body(content, write, unlink_media)?;
    let added = api.add_comment_to(content_type, id, &adf).await;
    let comment_id = api
        .hint_content_type(added, content_type, id, BLOG_FLAG_MCP)
        .await?;

    let result = CommentAddResult {
        ok: true,
        message: describe_added_comment(comment_id.as_deref(), content_type, id),
        id,
        comment_id: comment_id.as_deref(),
        kind: CommentKind::Footer,
    };
    to_yaml(&result)
}

/// Posts an inline (anchored) comment to a Confluence page or blog post.
///
/// `anchor_text` must appear at least once in its body; for ambiguous
/// anchors, `match_index_1based` (1-based) selects which occurrence to bind to.
pub async fn add_inline_comment_result(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    content: &str,
    anchor_text: &str,
    match_index_1based: Option<usize>,
    unlink_media: bool,
) -> Result<String> {
    let write = CommentWrite::Add(content_type, id);
    let adf = comment_body(content, write, unlink_media)?;
    let added = async {
        let anchor = api
            .resolve_anchor_in(content_type, id, anchor_text, match_index_1based)
            .await?;
        let comment_id = api
            .add_inline_comment_to(content_type, id, &adf, &anchor)
            .await?;
        anyhow::Ok((anchor, comment_id))
    }
    .await;
    let (anchor, comment_id) = api
        .hint_content_type(added, content_type, id, BLOG_FLAG_MCP)
        .await?;

    let result = CommentAddResult {
        ok: true,
        message: describe_added_inline_comment(comment_id.as_deref(), content_type, id, &anchor),
        id,
        comment_id: comment_id.as_deref(),
        kind: CommentKind::Inline,
    };
    to_yaml(&result)
}

/// Replies to a footer or inline comment and returns the new comment's ID as
/// YAML.
///
/// The markdown `content` is converted to ADF before posting.
pub async fn reply_comment_result(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    content: &str,
    unlink_media: bool,
) -> Result<String> {
    let write = CommentWrite::Reply(kind, comment_id);
    let adf = comment_body(content, write, unlink_media)?;
    let reply = api.add_comment_reply(comment_id, kind, &adf).await?;
    let result = CommentReplyResult {
        ok: true,
        message: reply_headline(
            &reply,
            &format!(
                "`confluence_comment_replies` with `comment_id: {}` and `kind: {}`",
                reply.parent_id, reply.kind
            ),
        ),
        id: reply.id.as_deref(),
        kind: reply.kind,
        parent_comment_id: &reply.parent_id,
        notes: reply_notes(&reply, "`confluence_comment_reopen`"),
    };
    to_yaml(&result)
}

/// Builds the YAML output for the `confluence_comment_audit` tool.
pub async fn audit_comments_yaml(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
) -> Result<String> {
    let drifts = api
        .hint_content_type(
            audit_inline_comments(api, content_type, id).await,
            content_type,
            id,
            BLOG_FLAG_MCP,
        )
        .await?;
    to_yaml(&drifts)
}

/// Edits a comment's body and returns the outcome as YAML.
pub async fn edit_comment_result(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    content: &str,
    expected_version: Option<u32>,
    unlink_media: bool,
) -> Result<String> {
    let write = CommentWrite::Edit(kind, comment_id);
    let adf = comment_body(content, write, unlink_media)?;
    api.update_page_comment(comment_id, kind, &adf, expected_version)
        .await?;
    let result = MutationResult {
        ok: true,
        message: format!("Comment {comment_id} updated."),
        id: comment_id,
        labels: &[],
    };
    to_yaml(&result)
}

/// Deletes a comment and returns the outcome as YAML.
///
/// Refuses without an explicit `confirm`, and refuses a comment with replies
/// without `orphan_replies`, which reports them under `warnings`. A dry run
/// needs no `confirm`: it reads the comment and says what would be deleted, or
/// fails as the delete would.
///
/// The message of a delete names a highlight mark it leaves in the body
/// (rust-works/jiraiya#683).
pub async fn delete_comment_result(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    orphan_replies: bool,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to delete comment {comment_id}: pass `confirm: true` to authorise this irreversible operation."
        );
    }
    let on_replies = if orphan_replies {
        OnReplies::Orphan
    } else {
        OnReplies::Refuse(Some("set `orphan_replies: true`"))
    };
    if dry_run {
        let path = request_path(&api.comment_delete_url(comment_id, kind)?);
        let target = api
            .comment_delete_target(comment_id, kind, on_replies)
            .await?;
        let notice = target
            .replies_notice()
            .map(|notice| format!(" {notice}"))
            .unwrap_or_default();
        return dry_run_outcome_yaml(
            format!("{} would be deleted.{notice}", capitalised(&target.name)),
            "DELETE",
            path,
            None,
        );
    }
    let deleted = api
        .delete_page_comment(comment_id, kind, on_replies)
        .await?;
    // For a call cancelled during the delete.
    TaskCall::current().record(format!("Deleted comment {comment_id}"));
    let mut message = format!("Comment {comment_id} deleted.");
    if let Some(note) = deleted.mark_note() {
        message = format!("{message} {note}");
    }
    let result = MutationResult {
        ok: true,
        message,
        id: comment_id,
        labels: &[],
    };
    let warnings: Vec<String> = deleted.replies_warning().into_iter().collect();
    to_yaml(&result).map(|yaml| prepend_warnings_key(&warnings, yaml))
}

/// Resolves (`resolved = true`) or reopens (`resolved = false`) an inline
/// comment and returns the outcome as YAML.
pub async fn set_comment_resolved_result(
    api: &ConfluenceApi,
    comment_id: &str,
    resolved: bool,
) -> Result<String> {
    api.set_inline_comment_resolved(comment_id, resolved)
        .await?;
    let verb = if resolved { "resolved" } else { "reopened" };
    let result = MutationResult {
        ok: true,
        message: format!("Inline comment {comment_id} {verb}."),
        id: comment_id,
        labels: &[],
    };
    to_yaml(&result)
}

/// Moves an inline comment's anchor and returns the outcome as YAML.
///
/// With `dry_run`, the move is computed and validated but the page or blog
/// post is not written.
// One argument for each parameter of the `confluence_comment_reanchor` tool.
#[allow(clippy::too_many_arguments)]
pub async fn reanchor_comment_result(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    comment_id: &str,
    anchor_text: &str,
    match_index: Option<usize>,
    overwrite_editor_draft: bool,
    dry_run: bool,
) -> Result<String> {
    let outcome = reanchor_inline_comment(
        api,
        content_type,
        id,
        comment_id,
        anchor_text,
        match_index,
        on_editor_draft(overwrite_editor_draft),
        dry_run,
    )
    .await;
    let outcome = api
        .hint_content_type(outcome, content_type, id, BLOG_FLAG_MCP)
        .await?;
    to_yaml(&outcome)
}

/// Builds the YAML output for the `confluence_label_list` tool.
pub async fn list_labels_yaml(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    limit: usize,
) -> Result<String> {
    let (_, mut labels) = api.find_labels(content_type, id, LABELS_MCP, None).await?;
    if limit > 0 {
        labels.truncate(limit);
    }
    to_yaml(&labels)
}

/// Adds labels to a Confluence page or blog post and returns a YAML
/// confirmation, which names what the ID is (see
/// [`ConfluenceApi::find_labels`]).
pub async fn add_labels_result(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    labels: &[String],
) -> Result<String> {
    if labels.is_empty() {
        anyhow::bail!("`labels` must contain at least one label");
    }

    let (content_type, labels) = api
        .add_labels_to(content_type, id, labels, LABELS_MCP)
        .await?;
    let (added, present) = (&labels.added, &labels.already_present);
    let mut message = if added.is_empty() {
        format!("Added no labels to {content_type} {id}.")
    } else {
        format!("Added {} label(s) to {content_type} {id}.", added.len())
    };
    // For a call cancelled during the last request (rust-works/jiraiya#625).
    TaskCall::current().record(if added.is_empty() {
        format!("Added no labels to {content_type} {id}")
    } else {
        format!("Added {} to {content_type} {id}", added.join(", "))
    });
    if !present.is_empty() {
        message.push_str(&format!(" Already on it: {}.", present.join(", ")));
    }
    to_yaml(&LabelAddResult {
        ok: true,
        message,
        id,
        labels: added,
        already_present: present,
    })
}

/// Removes labels from a Confluence page or blog post and returns a YAML
/// confirmation.
///
/// The labels are read first, and only the names on the content are removed:
/// `labels` lists those removed and `not_present` the others, for which
/// nothing is sent. The confirmation names what the ID is (see
/// [`ConfluenceApi::find_labels`]). A dry run needs no `confirm`: it reads the
/// labels and says what would be removed.
pub async fn remove_labels_result(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    labels: &[String],
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if labels.is_empty() {
        anyhow::bail!("`labels` must contain at least one label");
    }
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to remove labels from {content_type} {id}: pass `confirm: true` to authorise this destructive operation."
        );
    }
    if dry_run {
        return label_removal_preview(api, content_type, id, labels).await;
    }

    let (content_type, present, absent) = plan_label_removal(api, content_type, id, labels).await?;
    let removed = api
        .remove_labels_from(content_type, id, &present)
        .await
        .map_err(|error| {
            if absent.is_empty() {
                return error;
            }
            // The failure counts only the names sent, so name the others too.
            error.context(format!(
                "Removing label(s) {} from {content_type} {id} failed. {}",
                present.join(", "),
                not_on_content(content_type, id, &absent)
            ))
        })?;
    let mut message = if removed.is_empty() {
        format!("Removed no labels from {content_type} {id}.")
    } else {
        TaskCall::current().record(format!(
            "Removed {} from {content_type} {id}",
            removed.join(", ")
        ));
        format!(
            "Removed {} label(s) from {content_type} {id}.",
            removed.len()
        )
    };
    if !absent.is_empty() {
        message.push(' ');
        message.push_str(&not_on_content(content_type, id, &absent));
    }

    to_yaml(&LabelRemovalResult {
        mutation: MutationResult {
            ok: true,
            message,
            id,
            labels: &removed,
        },
        not_present: &absent,
    })
}

/// YAML response of the `confluence_label_remove` tool.
#[derive(Serialize)]
struct LabelRemovalResult<'a> {
    #[serde(flatten)]
    mutation: MutationResult<'a>,
    /// The names that were not on the content.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    not_present: &'a [String],
}

/// Reads the labels of content `id` for a removal of `labels`, and returns
/// what the content is, the names on it and the names that are not. The call
/// and its dry run both send requests only for the former: Confluence answers
/// the removal of a label that is not there with a 404
/// (rust-works/jiraiya#709).
async fn plan_label_removal(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    labels: &[String],
) -> Result<(ConfluenceContentType, Vec<String>, Vec<String>)> {
    // A bad name is refused before the ID is read.
    let names = label_names(labels)?;
    let (content_type, on) = api
        .label_removal_target(content_type, id, LABELS_MCP)
        .await?;
    let (present, absent) = partition_labels(names, &on);
    Ok((content_type, present, absent))
}

/// The sentence naming the labels of a removal that are not on the content.
fn not_on_content(content_type: ConfluenceContentType, id: &str, absent: &[String]) -> String {
    format!("Not on {content_type} {id}: {}.", absent.join(", "))
}

/// The dry run of a label removal: which of `labels` are on the content and
/// would be removed, with the request for each, and which are not. When none
/// is there, it says that nothing would change.
async fn label_removal_preview(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    labels: &[String],
) -> Result<String> {
    let (content_type, present, absent) = plan_label_removal(api, content_type, id, labels).await?;
    if present.is_empty() {
        return dry_run_no_change_yaml(format!(
            "No labels would be removed from {content_type} {id}: it does not have label(s) {}.",
            absent.join(", ")
        ));
    }
    let mut paths = Vec::with_capacity(present.len());
    for name in &present {
        paths.push(request_path(&api.label_removal_url(id, name)?));
    }
    let not_on = if absent.is_empty() {
        String::new()
    } else {
        format!(" {}", not_on_content(content_type, id, &absent))
    };
    dry_run_deletes_yaml(
        format!(
            "{} label(s) would be removed from {content_type} {id}: {}.{not_on}",
            present.len(),
            present.join(", ")
        ),
        paths,
    )
}

/// Copies a page and returns YAML naming the new one, with the title it got.
async fn copy_result(
    api: &ConfluenceApi,
    page_id: &str,
    destination: &CopyDestination,
    title: &str,
    options: CopyOptions,
) -> Result<String> {
    #[derive(Serialize)]
    struct CopyResult<'a> {
        #[serde(flatten)]
        copy: CopiedPage,
        /// Present when Confluence changed the title.
        #[serde(skip_serializing_if = "Option::is_none")]
        requested_title: Option<&'a str>,
    }

    let copy = api.copy_page(page_id, destination, title, options).await?;
    let changed = copy.title.as_deref().is_some_and(|stored| stored != title);
    to_yaml(&CopyResult {
        copy,
        requested_title: changed.then_some(title),
    })
}

/// How long `confluence_copy` waits for a tree copy: shorter than the CLI's
/// ten minutes, since an MCP client gives up on a slow call and would lose
/// the task ID.
pub(super) const MCP_LONG_TASK_WAIT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);

/// How a tree copy waits for its task (`None` returns at once): the poll
/// interval and timeout.
type LongTaskWait = Option<(std::time::Duration, std::time::Duration)>;

/// Runs the `confluence_copy` tool: a single-page copy, or with `recursive` a
/// page hierarchy copy that waits for its task as `wait` says.
///
/// # Errors
///
/// When the parameters do not fit the mode, or a request fails before a tree
/// copy's task is started. Once it is, the result always carries `task_id`:
/// a failed task or wait is reported in `failure`, so a retry does not copy
/// the tree twice.
///
/// A copy is not started once `call` is cancelled, and a wait stops when it
/// is, with a `failure` that says the task continues (rust-works/jiraiya#417).
async fn run_confluence_copy(
    api: &ConfluenceApi,
    params: &ConfluenceCopyParams,
    wait: LongTaskWait,
    call: &TaskCall,
) -> Result<String> {
    /// The result of a page hierarchy copy.
    #[derive(Serialize)]
    struct HierarchyCopyResult {
        /// The long-running task, for `confluence_long_task_status`.
        task_id: String,
        /// Why the task failed, or why waiting for it did.
        #[serde(skip_serializing_if = "Option::is_none")]
        failure: Option<String>,
        /// The finished task, when the copy was waited for. Last, so that the
        /// response cap cuts it alone (see [`copy_tool_result`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        task: Option<ConfluenceLongTask>,
    }

    let options = params
        .include
        .as_deref()
        .map_or_else(CopyOptions::default, CopyOptions::from_items);
    if !params.recursive {
        if params.title_prefix.is_some()
            || params.title_search.is_some()
            || params.title_replace.is_some()
            || params.wait.is_some()
        {
            anyhow::bail!(
                "`title_prefix`, `title_search`, `title_replace` and `wait` apply only with \
                 `recursive: true`. Nothing was copied."
            );
        }
        let destination = match (&params.parent_id, &params.space_key) {
            (Some(parent), None) => CopyDestination::ParentPage(parent.clone()),
            (None, Some(space)) => CopyDestination::Space(space.clone()),
            _ => anyhow::bail!(
                "Give exactly one of `parent_id` and `space_key`. Nothing was copied."
            ),
        };
        let Some(title) = params.title.as_deref() else {
            anyhow::bail!("Give the new page's `title`. Nothing was copied.");
        };
        call.check_not_cancelled()?;
        return copy_result(api, &params.page_id, &destination, title, options).await;
    }

    if params.space_key.is_some() || params.title.is_some() {
        anyhow::bail!(
            "`space_key` and `title` do not apply with `recursive: true`: a tree copy goes \
             under `parent_id` and keeps its titles, renamed by `title_prefix` or \
             `title_search`/`title_replace`. Nothing was copied."
        );
    }
    let Some(parent) = params.parent_id.as_deref() else {
        anyhow::bail!(
            "Give `parent_id`: a tree copy goes under a parent page or folder. Nothing was copied."
        );
    };
    let replace = match (&params.title_search, &params.title_replace) {
        (Some(search), Some(replace)) => Some((search.clone(), replace.clone())),
        (None, None) => None,
        _ => anyhow::bail!(
            "Give both `title_search` and `title_replace`, or neither. Nothing was copied."
        ),
    };
    let titles = TitleOptions {
        prefix: params.title_prefix.clone(),
        replace,
    };
    call.check_not_cancelled()?;
    let task_id = api
        .copy_page_hierarchy(&params.page_id, parent, options, &titles)
        .await?;
    let (task, mut failure) = match wait {
        Some((interval, timeout)) => {
            call.announce(format!(
                "Confluence copy task {task_id} started; waiting for it. Cancelling stops the \
                 wait, not the copy: `confluence_long_task_status` reads it."
            ))
            .await;
            let waited = api.wait_for_long_task(&task_id, interval, timeout);
            match call.unless_cancelled(waited).await {
                Some(Ok(task)) => {
                    let failure = task.failure();
                    (Some(task), failure)
                }
                None => (
                    None,
                    Some(call.stopped_waiting(
                        "Confluence",
                        "confluence_long_task_status",
                        &task_id,
                    )),
                ),
                Some(Err(e)) => (
                    None,
                    Some(format!(
                        "The copy was started, but waiting for it failed: {e:#}. It may still \
                         be running: check it with `confluence_long_task_status`."
                    )),
                ),
            }
        }
        None => (None, None),
    };
    // The task's own lists are whole; `failure` joins them, and the response cap
    // does not cut it.
    failure.iter_mut().for_each(shorten_reason);
    to_yaml(&HierarchyCopyResult {
        task_id,
        failure,
        task,
    })
}

/// The answer of `confluence_copy`, which the response cap never cuts but for
/// the `task` of a finished tree copy, whose messages grow with the tree: the
/// new page, or the `task_id` and any `failure`.
fn copy_tool_result(yaml: String) -> CallToolResult {
    let record = yaml.find("\ntask:\n").map_or(yaml.len(), |at| at + 1);
    build_record_result(yaml, 0..record)
}

/// Builds the YAML output for the `confluence_user_search` tool.
///
/// `limit` of `None` defaults to 25, matching the CLI. A limit of `0`
/// requests every match.
pub async fn search_users_yaml(
    client: &AtlassianClient,
    query: &str,
    limit: u32,
) -> Result<String> {
    let results = client.search_confluence_users(query, limit).await?;
    to_yaml(&results)
}

/// Builds the YAML output for the `confluence_user_get` tool — resolves the
/// given account IDs to user records.
pub async fn get_users_yaml(client: &AtlassianClient, account_ids: &[String]) -> Result<String> {
    let results = client.get_confluence_users(account_ids).await?;
    to_yaml(&results)
}

/// Embeds the `attachment:` references (and, with `upload_images`, the local
/// images) of the JFM `content` bound for the page or blog post of `store`
/// ([`embed_body`]).
///
/// `content_path` is the file the content was read from, if any: relative
/// image paths resolve against its directory. Content with nothing to embed
/// comes back as it is, without a request. `check` makes the checks of the
/// write before anything is uploaded ([`embed_body`]).
async fn embed_page_images<F, Fut>(
    store: ConfluenceAttachmentStore<'_>,
    content: String,
    content_path: Option<&str>,
    upload_images: bool,
    dry_run: bool,
    check: F,
) -> Result<String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if !has_embeddable_images(&content, upload_images) {
        return Ok(content);
    }
    let content_path = content_path
        .map(|path| resolve_local_path(path, "content_path"))
        .transpose()?;
    embed_body(
        &store,
        content,
        content_path.as_deref(),
        upload_images,
        dry_run,
        None,
        check,
    )
    .await
    .map(|embedded| embedded.markdown)
}

/// Uploads a file as an attachment and returns YAML for the resulting attachment.
///
/// `file_path` is resolved with [`resolve_local_path`], so a file that cannot
/// be read is reported by its absolute path.
pub async fn upload_attachment_result(
    api: &ConfluenceApi,
    page_id: &str,
    file_path: &str,
    filename: Option<&str>,
    comment: Option<&str>,
    minor_edit: bool,
) -> Result<String> {
    let path = resolve_local_path(file_path, "file_path")?;
    let uploaded = api
        .upload_attachment(page_id, &path, filename, comment, minor_edit)
        .await;
    let attachment = api
        .hint_page_or_blog_post(uploaded, page_id, ATTACHMENTS_MCP)
        .await?;
    let jfm = confluence_jfm(&attachment, page_id);
    to_yaml(&UploadedAttachment { attachment, jfm })
}

/// What [`upload_attachment_result`] returns: the attachment, and the JFM
/// image that embeds it when Confluence gave its `file_id`.
#[derive(Serialize)]
struct UploadedAttachment {
    #[serde(flatten)]
    attachment: ConfluenceAttachment,
    #[serde(skip_serializing_if = "Option::is_none")]
    jfm: Option<String>,
}

/// Uploads a new binary version of an existing attachment and returns YAML.
///
/// `file_path` is resolved as for [`upload_attachment_result`].
#[allow(clippy::too_many_arguments)]
pub async fn update_attachment_result(
    api: &ConfluenceApi,
    page_id: &str,
    attachment_id: &str,
    file_path: &str,
    filename: Option<&str>,
    comment: Option<&str>,
    minor_edit: bool,
) -> Result<String> {
    let path = resolve_local_path(file_path, "file_path")?;
    let attachment = api
        .update_attachment(page_id, attachment_id, &path, filename, comment, minor_edit)
        .await?;
    to_yaml(&attachment)
}

/// Builds the YAML output for the `confluence_attachment_list` tool.
pub async fn list_attachments_yaml(
    api: &ConfluenceApi,
    page_id: &str,
    cursor: Option<&str>,
    limit: u32,
) -> Result<String> {
    let listed = api.list_attachments(page_id, cursor, limit).await;
    let page: ConfluenceAttachmentPage = api
        .hint_page_or_blog_post(listed, page_id, ATTACHMENTS_MCP)
        .await?;
    to_yaml(&page)
}

/// Builds the YAML output for the `confluence_space_list` tool.
pub async fn list_spaces_yaml(
    api: &ConfluenceApi,
    keys: &[&str],
    type_: Option<&str>,
    status: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
) -> Result<String> {
    let page: ConfluenceSpacePage = api.list_spaces(keys, type_, status, cursor, limit).await?;
    to_yaml(&page)
}

/// Builds the YAML output for the `confluence_space_pages` tool.
///
/// Fetches one page of summary records for the space with key `space`.
/// Pagination is not auto-drained — callers thread `next_cursor` back to
/// fetch subsequent pages.
pub async fn fetch_space_pages_yaml(
    api: &ConfluenceApi,
    space: &str,
    status: Option<&str>,
    sort: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
) -> Result<String> {
    let page: PageSummaryPage = api
        .list_space_pages_by_key(space, status, sort, cursor, limit)
        .await?;
    to_yaml(&page)
}

/// Builds the YAML output for the `confluence_task_list` tool: resolves the
/// filters (space key, `me`, dates) and fetches one page of tasks.
pub async fn list_tasks_yaml(
    api: &ConfluenceApi,
    params: &ConfluenceTaskListParams,
) -> Result<String> {
    let query = TaskQuery {
        status: params
            .status
            .as_deref()
            .map(TaskStatus::parse)
            .transpose()?,
        assignee: params.assignee.clone(),
        created_by: params.created_by.clone(),
        completed_by: params.completed_by.clone(),
        space: params.space.clone(),
        page_id: params.page_id.clone(),
        blog_post_id: params.blog_post_id.clone(),
        due_from: params.due_from.clone(),
        due_to: params.due_to.clone(),
        created_from: params.created_from.clone(),
        created_to: params.created_to.clone(),
        completed_from: params.completed_from.clone(),
        completed_to: params.completed_to.clone(),
    };
    let filter = api.resolve_task_query(&query).await?;
    let page: TaskPage = api
        .list_tasks(
            &filter,
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await?;
    to_yaml(&page)
}

/// Builds the YAML output for the `confluence_task_update` tool.
pub async fn update_task_yaml(api: &ConfluenceApi, task_id: &str, status: &str) -> Result<String> {
    let status = TaskStatus::parse(status)?;
    to_yaml(&api.set_task_status(task_id, status).await?)
}

/// YAML result for the `confluence_attachment_download` tool.
#[derive(Debug, Serialize)]
struct AttachmentDownloadResult {
    /// Attachment ID.
    id: String,
    /// Attachment filename/title.
    title: String,
    /// MIME type, when reported by the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    /// Number of bytes written.
    bytes: usize,
    /// Absolute path on disk where the attachment was written.
    path: String,
}

/// Downloads an attachment to disk and returns YAML metadata describing it
/// (including its on-disk path).
pub async fn download_attachment_yaml(
    api: &ConfluenceApi,
    attachment_id: &str,
    output_path: Option<&str>,
    overwrite: bool,
) -> Result<String> {
    let attachment = api.get_attachment(attachment_id).await?;
    let path = resolve_attachment_path(output_path, &attachment.title, &attachment.id)?;
    if !overwrite {
        ensure_nothing_overwritten(std::slice::from_ref(&path))?;
    }
    let bytes = api.download_attachment_bytes(&attachment).await?;
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::fs::create_dir_all)
        .transpose()
        .with_context(|| format!("Failed to create parent directory for {}", path.display()))?;
    save_download(&path, &bytes, overwrite)?;
    let result = AttachmentDownloadResult {
        id: attachment.id,
        title: attachment.title,
        media_type: attachment.media_type,
        bytes: bytes.len(),
        path: path.to_string_lossy().into_owned(),
    };
    to_yaml(&result)
}

/// Resolves the destination path for a single downloaded attachment.
///
/// With no `output_path`, a fresh temp directory is created and the
/// attachment's title is written inside it. An `output_path` is first resolved
/// to an absolute path with [`resolve_local_path`]; one that names an existing
/// directory is joined with the title, otherwise it is used as the file.
/// The title is remote-controlled, so it is sanitized to its final path
/// component (falling back to the attachment ID) before joining.
fn resolve_attachment_path(
    output_path: Option<&str>,
    title: &str,
    attachment_id: &str,
) -> Result<PathBuf> {
    if let Some(p) = output_path {
        let path = resolve_local_path(p, "output_path")?;
        if path.is_dir() {
            Ok(path.join(attachment_filename(title, attachment_id)))
        } else {
            Ok(path)
        }
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("jiraiya-confluence-attachment-")
            .tempdir()
            .context("Failed to create temp dir for attachment download")?;
        Ok(tmp.keep().join(attachment_filename(title, attachment_id)))
    }
}

/// The dry run of an attachment delete, with `purge` or without: what it would
/// do to the attachment, as read, and the requests it would send.
async fn attachment_delete_preview(
    api: &ConfluenceApi,
    attachment_id: &str,
    purge: bool,
) -> Result<String> {
    let AttachmentDeleteTarget { name, status, .. } =
        api.attachment_delete_target(attachment_id).await?;
    let (removal, paths) = api
        .attachment_removal(attachment_id, status.as_deref(), purge)
        .with_context(|| format!("Deleting {name} would be refused"))?;
    let target = match removal {
        ContentRemoval::Purge => format!("Trashed {name}"),
        _ => capitalised(&name),
    };
    dry_run_deletes_yaml(format!("{target} would be {}.", removal.outcome()), paths)
}

/// Deletes an attachment and returns a YAML confirmation.
///
/// Refuses without an explicit `confirm`. A dry run needs none: it reads the
/// attachment and says what the delete would do, or fails as the delete would.
pub async fn delete_attachment_result(
    api: &ConfluenceApi,
    attachment_id: &str,
    purge: bool,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to delete attachment {attachment_id}: pass `confirm: true` to authorise this destructive operation."
        );
    }
    if dry_run {
        return attachment_delete_preview(api, attachment_id, purge).await;
    }
    api.delete_attachment(attachment_id, purge).await?;
    let message = format!(
        "Deleted attachment {attachment_id}{}.",
        if purge { " (purged)" } else { "" }
    );
    TaskCall::current().record(message.clone());
    let result = MutationResult {
        ok: true,
        message,
        id: attachment_id,
        labels: &[],
    };
    to_yaml(&result)
}

/// Lists who watches a page or a space and returns YAML `{total, watchers}`,
/// the first `offset` entries left out.
pub async fn list_watchers_yaml(
    api: &ConfluenceApi,
    params: &ConfluenceWatcherListParams,
) -> Result<String> {
    let target = WatchTarget::listed(params.content_id.as_deref(), params.space.as_deref())?;
    let options = WatcherListOptions {
        include_space: params.include_space,
        include_email: params.include_email,
    };
    let mut list = api.list_watchers(target, options).await?;
    list.watchers
        .drain(..params.offset.min(list.watchers.len()));
    to_yaml(&list)
}

/// Removes a watcher from a page, space or label and returns YAML
/// `{watching: false}`.
///
/// Refuses without an explicit `confirm`. A dry run needs none: it reads the
/// watch, and says what would be removed, or that nothing is there.
pub async fn remove_watcher_result(
    api: &ConfluenceApi,
    target: WatchTarget<'_>,
    account_id: Option<&str>,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to remove a watcher from {target}: pass `confirm: true` to authorise this destructive operation."
        );
    }
    if dry_run {
        let path = request_path(&api.watch_url(target, account_id)?);
        if !api.watch_removal_target(target, account_id).await? {
            let who = account_id.map_or_else(
                || "You are".to_string(),
                |account_id| format!("{account_id} is"),
            );
            return dry_run_no_change_yaml(format!(
                "{who} not watching {target}; nothing would be removed."
            ));
        }
        let watch = account_id.map_or_else(
            || format!("Your watch of {target}"),
            |account_id| format!("Watcher {account_id} of {target}"),
        );
        return dry_run_outcome_yaml(format!("{watch} would be removed."), "DELETE", path, None);
    }
    api.remove_watcher(target, account_id).await?;
    to_yaml(&serde_json::json!({ "watching": false }))
}

/// What a restriction grant or revocation says besides `status: ok`.
enum RestrictionNote {
    /// Nothing.
    None,
    /// Nothing was sent, for this reason: adds `changed: false` and it as the
    /// `message`.
    Unchanged(String),
    /// What the change did besides, as the `message`.
    Besides(String),
}

/// The YAML a restriction grant or revocation returns: `{status: ok}`, with
/// `group: {id, name}` when a group was looked up, and what `note` adds.
fn restriction_result(subject: &RestrictionSubject, note: RestrictionNote) -> Result<String> {
    let mut result = serde_json::json!({ "status": "ok" });
    match note {
        RestrictionNote::None => {}
        RestrictionNote::Unchanged(message) => {
            result["changed"] = false.into();
            result["message"] = message.into();
        }
        RestrictionNote::Besides(message) => result["message"] = message.into(),
    }
    add_group(&mut result, subject);
    to_yaml(&result)
}

/// Adds `group: {id, name}` to a result, when `subject` is a group.
fn add_group(result: &mut serde_json::Value, subject: &RestrictionSubject) {
    if let Some(group) = subject.group() {
        result["group"] = serde_json::json!({ "id": group.id, "name": group.name });
    }
}

/// Grants a user or group a content restriction, with what keeps the caller's
/// own access ([`ConfluenceApi::plan_restriction_grant`]).
///
/// Returns YAML `{status: ok}` (with the group it resolved, for a group). A
/// `message` says what the caller was granted too. For a user or group already
/// named, nothing is sent and the result says `changed: false`.
///
/// A dry run makes the same reads, and says what would be granted by which
/// requests, or that nothing would be.
pub async fn grant_restriction_result(
    api: &ConfluenceApi,
    content_id: &str,
    operation: &str,
    account_id: Option<&str>,
    group: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    let plan = api
        .plan_restriction_grant(content_id, operation, account_id, group)
        .await?;
    let who = plan.subject().label();
    if plan.is_in_place() {
        let none = format!(
            "{} already has the {operation} restriction for {who}",
            capitalised(plan.content())
        );
        return if dry_run {
            dry_run_no_change_yaml(format!("{none}; nothing would be granted."))
        } else {
            restriction_result(
                plan.subject(),
                RestrictionNote::Unchanged(format!("{none}; nothing was granted.")),
            )
        };
    }
    if dry_run {
        let besides = plan
            .foretold()
            .map_or_else(String::new, |said| format!(": {said}"));
        return dry_run_requests_yaml(
            format!(
                "The {operation} restriction on {} would be granted to {who}{besides}.",
                plan.content()
            ),
            "PUT",
            plan.urls().map(request_path).collect(),
        );
    }
    api.apply_restriction_grant(&plan).await?;
    let note = plan.granted_too().map_or(RestrictionNote::None, |said| {
        RestrictionNote::Besides(format!("{}.", capitalised(&said)))
    });
    restriction_result(plan.subject(), note)
}

/// Revokes a user's or group's content restriction and returns YAML
/// `{status: ok}` (with the group it resolved, for a group).
///
/// What the content is and whether the restriction is in place are read first. For one that is not,
/// nothing is sent and the result says `changed: false`: Confluence answers its
/// removal with a 404 (rust-works/jiraiya#709).
///
/// Refuses without an explicit `confirm`. A dry run needs none: it makes the
/// same read, and says what would be revoked, or that nothing would be.
pub async fn revoke_restriction_result(
    api: &ConfluenceApi,
    content_id: &str,
    operation: &str,
    account_id: Option<&str>,
    group: Option<&str>,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to revoke a restriction on content {content_id}: pass `confirm: true` to authorise this destructive operation."
        );
    }
    let restriction = api
        .resolve_restriction(content_id, operation, account_id, group)
        .await?;
    let who = restriction.subject.label();
    let target = api
        .restriction_removal_target(content_id, &restriction)
        .await?;
    if !target.in_place {
        let none = format!(
            "{} has no {operation} restriction for {who}",
            capitalised(&target.name)
        );
        return if dry_run {
            dry_run_no_change_yaml(format!("{none}; nothing would be revoked."))
        } else {
            restriction_result(
                &restriction.subject,
                RestrictionNote::Unchanged(format!("{none}; nothing was revoked.")),
            )
        };
    }
    if dry_run {
        return dry_run_outcome_yaml(
            format!(
                "The {operation} restriction on {} from {who} would be revoked.",
                target.name
            ),
            "DELETE",
            request_path(restriction.url()),
            None,
        );
    }
    api.revoke_restriction(&restriction).await?;
    restriction_result(&restriction.subject, RestrictionNote::None)
}

/// Sets the general access of content.
///
/// Returns YAML `{status: ok}` with `id`, `type`, `general_access` and
/// `previous`. Nothing is sent when it is already what is asked, and the result
/// says `changed: false`.
///
/// Refuses without an explicit `confirm`. A dry run needs none: it makes the
/// same read, and says what would change, or that nothing would.
pub async fn set_general_access_result(
    api: &ConfluenceApi,
    content_id: &str,
    general_access: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to change the general access of content {content_id}: pass `confirm: true` to authorise this change of who may reach it."
        );
    }
    let wanted: GeneralAccess = general_access.parse()?;
    let target = api.find_access_target(content_id).await?;
    let content = target.label();
    if target.general_access == wanted.as_str() {
        let none = format!("The general access of {content} is already {general_access}");
        return if dry_run {
            dry_run_no_change_yaml(format!("{none}; nothing would change."))
        } else {
            to_yaml(&serde_json::json!({
                "status": "ok",
                "changed": false,
                "message": format!("{none}; nothing was changed."),
            }))
        };
    }
    if dry_run {
        return dry_run_outcome_yaml(
            format!(
                "The general access of {content} would change from {} to {general_access} ({}).",
                target.general_access,
                wanted.effect()
            ),
            "PUT",
            request_path(&api.general_access_url(&target)?),
            Some(serde_json::json!({ "state": wanted.api_value() })),
        );
    }
    api.set_general_access(&target, wanted).await?;
    to_yaml(&serde_json::json!({
        "status": "ok",
        "id": target.id,
        "type": target.content_type,
        "general_access": wanted.as_str(),
        "previous": target.general_access,
    }))
}

/// Lists a user or group in the specific access of content.
///
/// Returns YAML `{status: ok}`, with `previous` (how it was listed), `note`
/// (why the entry has no effect, if it has none) and `group`. One already
/// listed that way is not sent, and the result says `changed: false`.
pub async fn grant_access_result(
    api: &ConfluenceApi,
    content_id: &str,
    operation: &str,
    account_id: Option<&str>,
    group: Option<&str>,
) -> Result<String> {
    let read = api
        .read_subject_access(content_id, Some(operation), account_id, group)
        .await?;
    let mut result = serde_json::json!({ "status": "ok" });
    if read.operations == [operation] {
        result["changed"] = false.into();
        result["message"] = format!(
            "The specific access of {} already lists {} with {operation}; nothing was changed.",
            read.target.label(),
            read.subject.label()
        )
        .into();
    } else {
        api.grant_access(&read.target, &read.subject, operation)
            .await?;
        if !read.operations.is_empty() {
            result["previous"] = read.operations.clone().into();
        }
    }
    if let Some(note) = inactive_entry_note(&read.target.general_access, operation) {
        result["note"] = note.into();
    }
    add_group(&mut result, &read.subject);
    to_yaml(&result)
}

/// Takes a user or group off the specific access of content.
///
/// Returns YAML `{status: ok}`, with `removed` (how it was listed) and
/// `group`. For one that is not listed, nothing is sent and the result says
/// `changed: false`.
///
/// Refuses without an explicit `confirm`. A dry run needs none: it makes the
/// same reads, and says what would be removed, or that nothing would be.
pub async fn revoke_access_result(
    api: &ConfluenceApi,
    content_id: &str,
    account_id: Option<&str>,
    group: Option<&str>,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if !confirm && !dry_run {
        anyhow::bail!(
            "Refusing to remove an entry from the specific access of content {content_id}: pass `confirm: true` to authorise this destructive operation."
        );
    }
    let read = api
        .read_subject_access(content_id, None, account_id, group)
        .await?;
    let who = read.subject.label();
    let content = read.target.label();
    let mut result = serde_json::json!({ "status": "ok" });
    if read.operations.is_empty() {
        let none = format!("The specific access of {content} does not list {who}");
        if dry_run {
            return dry_run_no_change_yaml(format!("{none}; nothing would be removed."));
        }
        result["changed"] = false.into();
        result["message"] = format!("{none}; nothing was removed.").into();
    } else {
        if dry_run {
            return dry_run_outcome_yaml(
                format!(
                    "The entry of {who}, listed with {}, would be removed from the specific \
                     access of {content}.",
                    read.operations.join(" and ")
                ),
                "DELETE",
                request_path(&api.revoke_access_url(&read.target, &read.subject)?),
                None,
            );
        }
        api.revoke_access(&read.target, &read.subject).await?;
        result["removed"] = read.operations.clone().into();
    }
    add_group(&mut result, &read.subject);
    to_yaml(&result)
}

/// Builds the YAML output for the `confluence_group_search` tool.
pub async fn search_groups_yaml(api: &ConfluenceApi, query: &str, limit: u32) -> Result<String> {
    to_yaml(&api.search_groups(query, limit).await?)
}

// ── Tool handlers ────────────────────────────────────────────────────

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_tool_router` fn.
#[tool_router(router = confluence_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: fetch a Confluence page as JFM markdown (default) or ADF JSON.
    #[tool(
        description = "Fetch a Confluence page by numeric ID (e.g. \"12345678\"). Returns JFM markdown by \
                       default — AI-friendly GitHub-style markdown, the form to read/edit then feed back to \
                       `confluence_write`/`confluence_create`. That output carries the `annotation-id` spans \
                       that anchor inline comments and the `localId` attributes of task items and other \
                       stateful nodes — preserve them verbatim when editing so a later `confluence_write` \
                       does not detach those comments. Pass format=\"adf\" for the raw ADF JSON \
                       (the on-the-wire document model) only when you need exact node structure. \
                       Pass format=\"storage\" for the raw Confluence XHTML storage format \
                       (Cloud gives it to read only, cut off at the response size limit; on Server and Data Center it is the one format that works, returned whole with its version, and the write tool takes it back). \
                       Pass `rendered: true` to see what the page shows, with macros (include, \
                       excerpt-include, table of contents, Jira issues and others) expanded by \
                       Confluence into readable markdown: a read-only document that no write \
                       accepts, cut off at the response size limit. Confluence fills in a single \
                       Jira issue's details and a page tree only in a browser, so the server looks \
                       them up and adds them, marked as added by jiraiya, or says why it could not \
                       (Jira is read only when `jira_read` is exposed). \
                       Pass `version` to read a specific historical version (an immutable snapshot) instead \
                       of the current head — useful for seeing what a reviewer was reading when they \
                       commented. Pass `section` (a heading, with `level`/`occurrence` to choose among \
                       headings of the same text) to read only that section, which costs far fewer \
                       tokens: edit it and give it back as the `content` of `confluence_patch` with \
                       the same `section`; `confluence_write` refuses it, since it is not the whole \
                       page. The whole document is returned inline; for a page too large for \
                       that, `confluence_read_to_file` writes it to a file instead. This \
                       reads a single page; to fetch a whole page tree or an entire space to disk, use \
                       `confluence_download` instead. \
                       NOTE: inline-comment anchors do NOT follow text edits — to detect/repair drifted \
                       comments use `confluence_comment_audit` / `confluence_comment_reanchor`. \
                       Any author/version metadata is returned as Atlassian account IDs — resolve them to \
                       display names with `confluence_user_get`. \
                       Mirrors `jiraiya confluence read`.",
        annotations(
            title = "Read Confluence page",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_read(
        &self,
        Parameters(params): Parameters<ConfluenceReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let read_as = read_as_of(
            params.format.as_deref(),
            params.rendered,
            &params.section,
            &self.tool_access,
        )
        .map_err(tool_error)?;
        let (text, note) = read_content_noted(
            ConfluenceContentType::Page,
            &params.id,
            read_as.clone(),
            None,
            params.version,
        )
        .await
        .map_err(tool_error)?;
        Ok(noted_read_result(&read_as, text, note))
    }

    /// Tool: fetch a Confluence page into a local file.
    #[tool(
        description = "Fetch a Confluence page as `confluence_read` does (same `id`, `format`, \
                       `version`, `rendered`, `section`, `level` and `occurrence`) \
                       and write it to the local file `output_file` instead of returning it, for a page too large to return inline. Returns a short \
                       YAML summary (path/bytes/format, with the absolute path written); the \
                       assistant can then read the file with offset/limit, and send it back \
                       with `confluence_write`'s `content_path`. A leading `~` in \
                       `output_file` names the home directory and a relative path resolves \
                       against the server's working directory. An existing file is refused, \
                       before fetching, unless `overwrite` is true. Mirrors \
                       `jiraiya confluence read` with its output redirected to a file.",
        annotations(
            title = "Read Confluence page to a file",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_read_to_file(
        &self,
        Parameters(params): Parameters<ConfluenceReadToFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let read_as = read_as_of(
            params.read.format.as_deref(),
            params.read.rendered,
            &params.read.section,
            &self.tool_access,
        )
        .map_err(tool_error)?;
        let output_file =
            prepare_output_file(&params.output_file, params.overwrite).map_err(tool_error)?;
        let summary = run_confluence_read(
            &params.read.id,
            read_as,
            Some(&output_file),
            params.read.version,
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(summary))
    }

    /// Tool: search Confluence content by CQL.
    #[tool(
        description = "Search Confluence using CQL (Confluence Query Language), e.g. \
                       `space = ENG AND title ~ \"architecture\"`. Provide either a raw `cql` \
                       string, or the convenience filters `space` / `title` / `text` / `type` \
                       (ANDed together, pages unless `type` says otherwise, and not combinable \
                       with `cql`) — one of the two is required. `title` is Confluence's word \
                       search: it matches whole words, not parts of words; end a word with `*` \
                       for a prefix (`chil*`). `text` searches the title, body and labels. An \
                       empty string counts as not given. \
                       Returns YAML: per hit its `type` (`page`, `blogpost`, `attachment`, \
                       `comment`, `folder`, `space`, ...), `id`, `title`, `space_key`, `url`, an \
                       `excerpt` (`excerpt`: `highlight`, `indexed` or `none`), \
                       `last_modified`, and `parent_id`/`parent_title`; then `total` (returned), \
                       `total_size` (every match) and `has_more`. Feed a page ID into \
                       `confluence_read` for the body. On Server and Data Center a user hit's \
                       `id` is the user name, and excerpts and titles come as the server sends \
                       them, which may hold HTML entities. Use \
                       `confluence_children`/`confluence_space_pages` instead when you want to \
                       enumerate a known page tree or space rather than query by text. \
                       Mirrors `jiraiya confluence search`.",
        annotations(
            title = "Search Confluence",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_search(
        &self,
        Parameters(params): Parameters<ConfluenceSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        // Reuse the CLI's CQL builder so both surfaces assemble identical
        // queries from a raw `cql` or the filters.
        let types = params.types.unwrap_or_default();
        let cql = crate::cli::atlassian::confluence::search::build_cql_from_filters(
            params.cql.as_deref(),
            crate::cli::atlassian::confluence::search::SearchFilters {
                space: params.space.as_deref(),
                title: params.title.as_deref(),
                text: params.text.as_deref(),
                types: &types,
            },
        )
        .map_err(|err| McpError::invalid_params(err.to_string(), None))?
        .ok_or_else(|| {
            McpError::invalid_params(
                "Provide a raw `cql` query, or at least one filter (`space`, `title`, `text`, \
                 `type`)"
                    .to_string(),
                None,
            )
        })?;
        let excerpt = match params.excerpt.as_deref().map(str::trim) {
            None | Some("") => SearchExcerpt::default(),
            Some(value) => value
                .parse()
                .map_err(|err: anyhow::Error| McpError::invalid_params(err.to_string(), None))?,
        };
        let yaml = run_confluence_search(&cql, params.limit.unwrap_or(20), excerpt)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: create a new Confluence page.
    #[tool(
        description = "Create a NEW Confluence page (use `confluence_write` to overwrite an existing \
                       page identified by its ID). Builds from explicit fields or from a full JFM \
                       `document` (frontmatter + body, e.g. the output of `confluence_read`). \
                       With a `document`, `space_key`/`title`/`parent_id` come from the \
                       frontmatter and the body becomes the page body — enabling the \
                       read → edit → create round-trip. Explicit `space_key`/`title`/`parent_id` \
                       override frontmatter and a warning is returned when they do. A `document` \
                       whose `instance` names another site is refused when it gives the parent, \
                       and otherwise created with a warning. `content` is the body alone: one \
                       that opens with frontmatter is refused. A body (or template) holding \
                       media the new page would not show is refused, dry run included, unless \
                       `unlink_media: true`: media of a stored file, as a read of another page \
                       holds (`collection=contentId-...`), since a new page has no attachments, \
                       and media whose attachment Confluence cannot find \
                       (`id=UNKNOWN_MEDIA_ID`). To keep stored files, create without that \
                       media and add it with `confluence_write`, which links the attachment \
                       where it is, or set `unlink_media: true` and then upload files of the \
                       same names to the new page. JFM is \
                       GitHub-style markdown, NOT Confluence wiki markup — see resource \
                       `jiraiya://specs/jfm`. The `document`/`content` bodies each also accept a \
                       filesystem-path form (`document_path`/`content_path`) the server reads from \
                       disk — prefer it when the body is already on disk, to avoid emitting a large \
                       body inline. The page is published unless the document says \
                       `status: draft`. Set `dry_run: true` first when uncertain about \
                       required fields or formatting — validates the input, makes the create's \
                       checks (the space; the title, which no other current or archived page of \
                       the space may have; the parent, which must be in the space), and returns \
                       the request that would be sent (method, path, body) without creating the \
                       page. \
                       To create the page from a template (see `confluence_template_list`), \
                       pass `template_id` with `space_key` and `title` (and `parent_id` if \
                       wanted) and no `document` or `content`: the page gets the template's \
                       body and labels. `variables` fills the template's variables by name, \
                       as text; a variable given none shows on the page as `{name}`, with a \
                       warning, and a name the template lacks is an error. \
                       Returns the new page's ID. \
                       On Confluence Server and Data Center pass `format: \"storage\"` with `space_key`, `title` and `content`, which is sent as it is. \
                       Mirrors `jiraiya confluence create` (and its `--dry-run` and \
                       `--template`). \
                       With `format: \"storage\"` a dry run checks only the input and reads \
                       nothing from the site.",
        annotations(
            title = "Create Confluence page",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_create(
        &self,
        Parameters(params): Parameters<ConfluenceCreateToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_create_tool(&params).await.map_err(tool_error)?;
        Ok(change_result(params.create.dry_run, text))
    }

    /// Tool: update a Confluence page's body (and optionally title).
    #[tool(
        description = "Overwrite an EXISTING Confluence page's body (identified by `id`) from JFM \
                       markdown (default) or raw ADF JSON. This fully replaces the body — to create a \
                       brand-new page instead, use `confluence_create`. \
                       DATA LOSS: edit the JFM returned by `confluence_read` rather than hand-authoring a \
                       fresh body, and keep its `annotation-id` spans and `localId`s intact. An inline \
                       comment is anchored by the span around the text it highlights; a body that drops \
                       the span of an open inline comment would detach it (it stays open but highlights \
                       nothing), so such a write, and its dry run, is refused, naming the comments, \
                       unless `detach_comments: true`. A comment made after the document was read \
                       (not in its `comment_markers`, which keep as read) keeps its highlight when \
                       the text it is on and around has not changed. \
                       Unchanged media on the page whose attachment Confluence cannot find \
                       (read as `id=UNKNOWN_MEDIA_ID`, as when the attachment is in the trash) \
                       keeps its original `ri:attachment` reference from the page's storage \
                       format; any other unknown media would be stored as `UNKNOWN_ATTACHMENT` \
                       and is refused, dry run included, unless `unlink_media: true`. \
                       Confluence overwrites the page's draft in its editor with what is written: \
                       a write to a published page whose draft differs from it, and may hold \
                       unpublished changes, is refused, dry run included, unless \
                       `overwrite_editor_draft: true`. Ask the user before setting that. \
                       JFM is GitHub-style markdown, NOT Confluence wiki markup — see resource \
                       `jiraiya://specs/jfm` for syntax. \
                       Provide the body as `content` (inline) OR `content_path` (a filesystem \
                       path the server reads) — not both. Prefer `content_path` when the body is \
                       already on disk: emitting a large body inline is slow, and pages routinely \
                       exceed that threshold; the inline form is fine for short bodies. \
                       In JFM content, `![alt](attachment:<id or filename>)` embeds an attachment \
                       of the page as an image, and `upload_images: true` uploads and embeds \
                       images given by a local path (relative to `content_path`'s directory; not \
                       in a dry run), as for `confluence_comment_add`. \
                       JFM content that opens with a `---` line (after any byte-order mark or \
                       blank lines) is a document with frontmatter, checked against the page: its \
                       title and body are written, one describing another page, site or content type is \
                       refused (`allow_mismatch: true` writes its title and body anyway), and \
                       a changed `space_key`, `parent_id` or `status` is an error (move pages \
                       with `confluence_move`). \
                       The frontmatter `version` is an optimistic lock: if the page has changed \
                       since, the write fails with a version conflict — read the page again and \
                       reapply the change (`ignore_version: true` overwrites the newer version). \
                       A live doc can be edited without a new version, so a read of one also gives \
                       a `digest`: keep it, and the write is refused in the same way once the live \
                       doc has another title or body. A draft is updated as a draft; a trashed or \
                       archived page is not written. Content with the page's own title and body is \
                       not written: the result says no changes were detected (`allow_unchanged: \
                       true` sends it anyway). `version_message` is stored with the new \
                       version; a write with one is sent even when nothing else changes, \
                       except to a draft, which keeps no message. \
                       When Confluence accepts a write but makes no new \
                       version, the result says which version the page is still at. Set `dry_run: \
                       true` first when uncertain about required fields or formatting — validates \
                       the input, reads the page, and returns the request that would be sent \
                       (method, path, body) without updating it, under an `outcome` of \
                       `would update v6 -> v7`, `would update draft (no new version)`, \
                       `no changes` (with no request) or `unknown` (no credentials to read \
                       with). On Confluence Server and Data Center pass `format: \"storage\"` with `expected_version` (or `ignore_version: true`): the body is sent as it is. \
                       Mirrors `jiraiya confluence write \
                       --force` (and `--dry-run`).",
        annotations(
            title = "Overwrite Confluence page",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_write(
        &self,
        Parameters(params): Parameters<ConfluenceWriteParams>,
    ) -> Result<CallToolResult, McpError> {
        if confluence_storage::is_storage(params.format.as_deref()) {
            let text = write_storage_tool(ConfluenceContentType::Page, &params)
                .await
                .map_err(tool_error)?;
            return Ok(change_result(params.dry_run, text));
        }
        refuse_expected_version(params.expected_version).map_err(tool_error)?;
        let format = parse_format(params.format.as_deref()).map_err(tool_error)?;
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        let options = WriteOptions {
            allow_mismatch: params.allow_mismatch,
            ignore_version: params.ignore_version,
            detach_comments: params.detach_comments,
            unlink_media: params.unlink_media,
            allow_unchanged: params.allow_unchanged,
            overwrite_editor_draft: params.overwrite_editor_draft,
            version_message: params.version_message,
            dry_run: params.dry_run,
        };
        let text = write_content_with_images(
            ConfluenceContentType::Page,
            &params.id,
            content,
            params.content_path.as_deref(),
            params.upload_images,
            format,
            options,
        )
        .await
        .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: give a Confluence page to another owner. Requires `confirm: true`.
    #[tool(
        description = "Change the owner of a published Confluence page (identified by `id`) to \
                       the account `account_id` (find it with `confluence_user_search`). The \
                       page's stored title and body are sent back with the new owner. Requires \
                       `confirm: true`: once the page is another account's, \
                       only that account or an administrator of the space or of Confluence can \
                       change its owner again, so ask the user first. Only the page's owner or \
                       such an administrator may change it, the new owner needs access to the \
                       space and permission to edit the page, and neither a blog post's owner nor \
                       that of a space's home page can be changed. A page the account already owns \
                       is not written (`allow_unchanged: true` sends the change anyway). A page \
                       whose draft in the Confluence editor differs from it, and may hold \
                       unpublished changes, is refused, dry run included, unless \
                       `overwrite_editor_draft: true`; so is a page holding media Confluence \
                       cannot find. A live doc's owner is changed with a warning, as text \
                       being typed in it can be replaced. `dry_run: true` reads the page and returns the request that \
                       would be sent. Mirrors `jiraiya confluence set-owner`.",
        annotations(
            title = "Change Confluence page owner",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_set_owner(
        &self,
        Parameters(params): Parameters<ConfluenceSetOwnerParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_confluence_set_owner(&params)
            .await
            .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: delete a Confluence page. Destructive — requires `confirm: true`.
    #[tool(
        description = "Delete a Confluence page, alone or with its subtree. By default the \
                       page is moved to the space's trash, from which `confluence_restore` \
                       restores it, under the space's home page; the result names the page or \
                       folder it was under, which the trash does not keep. Without `recursive: \
                       true`, the pages and folders under it are not deleted: they move up to \
                       its parent, and a restore does not move them back. With `recursive: true` \
                       (Confluence Cloud only), every page and folder under the page is moved to \
                       the trash leaves first (refused whole when the subtree exceeds 500 items \
                       or holds non-current items such as drafts, or content types jiraiya \
                       cannot trash; cannot be combined with `purge` or `draft`): first call \
                       with `dry_run: true` to list every item and get `count`, then pass \
                       `confirm: true` and `expected_count` set to `count`, returning YAML \
                       `{root_id, space_key, count, former_parent, failure, ids, notes, results}`. \
                       Set `purge: true` (single page only) to delete permanently instead \
                       (requires space admin; a page already in the trash can only be purged). A \
                       draft that has never been published is not deleted but discarded, with \
                       `draft: true`: it is deleted permanently and does not go to the trash. \
                       The unpublished changes of a published page cannot be discarded. Requires \
                       `confirm: true` to prevent accidental deletions. Set `dry_run: true` (no \
                       `confirm` needed) to read the page and return what the delete would do \
                       (`outcome`) and the requests it would send, or the reason it would be \
                       refused, without deleting anything. Mirrors `jiraiya confluence delete \
                       --force` (and `--recursive`, `--draft`, `--dry-run`).",
        annotations(
            title = "Delete Confluence page",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_delete(
        &self,
        Parameters(params): Parameters<ConfluenceDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_confluence_delete(&params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(if params.recursive && !params.dry_run {
            let record = 0..text.find("\nresults:").map_or(text.len(), |at| at + 1);
            build_record_result(text, record)
        } else {
            change_result(params.dry_run, text)
        })
    }

    /// Tool: publish a Confluence draft.
    #[tool(
        description = "Publish a Confluence draft that has never been published (one created \
                       with `status: draft`) as version 1 of the page. `confluence_write` never \
                       publishes: it updates a draft as a draft. A published page is refused: \
                       the API cannot publish its unpublished changes. They must be published \
                       in the Confluence editor after checking them there, as a change made \
                       through the API can leave the editor's draft out of date. A trashed or \
                       archived page is refused too, and so is a draft whose title another \
                       current or archived page of the space holds, and so is one holding media \
                       whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`), which \
                       publishing would unlink: restore the attachment, or remove the media \
                       from the draft with `confluence_write` (writing it with \
                       `unlink_media: true` does not clear it, and can lose the reference). \
                       Set `dry_run: true` to read \
                       the page, check its title and return the request that would be sent \
                       (method, path, body) without publishing. Mirrors \
                       `jiraiya confluence publish --force` (and \
                       `--dry-run`).",
        annotations(
            title = "Publish Confluence draft",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_publish(
        &self,
        Parameters(params): Parameters<ConfluencePublishParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            let (client, _url) = create_client()?;
            publish_text(
                &ConfluenceApi::new(client),
                ConfluenceContentType::Page,
                &params.id,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: restore a Confluence page from the trash, or an earlier version.
    #[tool(
        description = "Restore a Confluence page. Without `version`, restores a trashed page \
                       (one deleted with `confluence_delete`) with its old title, body and \
                       version number, but not to its old place: Confluence puts it under the \
                       space's home page, and child pages that moved up when it was deleted \
                       stay where they are. The result names the parent it is under (a dry \
                       run says where it would go, in `outcome`); move it with \
                       `confluence_move`. A page that is not in the trash, or whose title \
                       another page has taken since, is refused. With `version`, restores that \
                       earlier version of a published page on the server: Confluence makes a new \
                       version holding that version's body exactly, with `message` as its \
                       message, keeping the current title unless `restore_title: true`, which is \
                       refused when another page of the space holds the old title now. A \
                       version whose body lacks the highlight of an open inline comment would \
                       detach the comment (it stays open but highlights nothing), so it is \
                       refused, dry run included, unless `detach_comments: true`; the result \
                       then names them, in `warning:` lines (a dry run lists them under its \
                       YAML's `warnings`). Restoring a `version` replaces the body of the page's \
                       draft in the Confluence editor, so it is also refused, dry run included, \
                       when that draft differs from the page and may hold unpublished changes, \
                       unless `overwrite_editor_draft: true` (ask the user first). A restore of a \
                       live doc also replaces at once, and for good, what is being typed there, \
                       which its draft does not yet hold, so no check sees it: the result warns of \
                       a live doc, so dry run first, and if it does, have the user confirm that \
                       nobody is typing there. Find version numbers with `confluence_history`. \
                       Prefer this to reading an old version and writing it back. Set `dry_run: \
                       true` to read the page and return the request that would be sent (method, \
                       path, body) without restoring anything. Mirrors `jiraiya confluence restore \
                       --force` (and `--dry-run`).",
        annotations(
            title = "Restore Confluence page",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_restore(
        &self,
        Parameters(params): Parameters<ConfluenceRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            check_restore_params(ConfluenceContentType::Page, &params)?;
            let (client, _url) = create_client()?;
            restore_text(
                &ConfluenceApi::new(client),
                ConfluenceContentType::Page,
                &params,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: move/reparent a Confluence page or folder.
    #[tool(
        description = "Move or reparent a Confluence page or folder, with everything under \
                       it. `page_id` is what moves and `target_id` a page or folder. \
                       `position` is `\"append\"` (default — target becomes new parent), \
                       `\"before\"`, or `\"after\"` (sibling reorder relative to target). \
                       It goes to the target's space: a target in another space is \
                       refused, and nothing moved, unless `allow_cross_space` is true. \
                       Blog posts, and content in the trash, cannot be moved or be targets. \
                       Example: `{\"page_id\": \"12345678\", \"target_id\": \"87654321\"}` \
                       puts the first under the second. \
                       Returns the new position as YAML (id, title, space_key, \
                       previous_space_key when the space changed, parent_id, ancestors). \
                       A move that happened succeeds even if the new position cannot \
                       be read back: the result then has a `warning` in place of what \
                       was not read, so do not repeat the move. \
                       Mirrors `jiraiya confluence move`.",
        annotations(
            title = "Move Confluence page or folder",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_move(
        &self,
        Parameters(params): Parameters<ConfluenceMoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = run_confluence_move(&params).await.map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: copy a Confluence page under a destination parent.
    #[tool(
        description = "Copy a Confluence page. Without `recursive`, copies the one page \
                       under `parent_id` (a page or folder) or to the top of the space \
                       `space_key`, as `title`, and returns YAML with the new page's id and \
                       title; if Confluence changed the title, as it does one already taken, \
                       `requested_title` is the one asked for. With `recursive: true`, copies \
                       the page and all its descendants under `parent_id` (a page or folder) \
                       as a long-running task, renaming the copies with `title_prefix` and/or \
                       `title_search`/`title_replace` (a copy into the source's own space \
                       needs one, as titles are unique in a space); returns YAML {task_id} \
                       plus, when `wait` (default true, up to 60 s), the finished `task` (its \
                       `destination_id` is the new root page, `pages_to_copy` the count) and \
                       any `failure`. `include` picks what is carried (default attachments, \
                       labels, properties; not permissions). Mirrors `jiraiya confluence \
                       copy`.",
        annotations(
            title = "Copy Confluence page",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_copy(
        &self,
        Parameters(params): Parameters<ConfluenceCopyParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            let wait = params
                .wait
                .unwrap_or(true)
                .then_some((LONG_TASK_WAIT_INTERVAL, MCP_LONG_TASK_WAIT_TIMEOUT));
            run_confluence_copy(&api, &params, wait, &TaskCall::current()).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(copy_tool_result(yaml))
    }

    /// Tool: show a Confluence long-running task.
    #[tool(
        description = "Show the progress or result of a Confluence long-running task, such \
                       as the page hierarchy copy `confluence_copy` starts with `recursive` \
                       or the archive `confluence_archive` starts. \
                       Returns YAML {id, name, status, finished, successful, \
                       percentage_complete, elapsed_ms, destination_id (a tree copy's new \
                       root page), pages_to_copy, messages, errors}. Server and Data Center \
                       do not say whether a task has finished, so `finished` is left out there \
                       (read `percentage_complete` and `successful`), as are `status`, \
                       `destination_id` and `pages_to_copy`. Mirrors `jiraiya \
                       confluence long-task status`.",
        annotations(
            title = "Show Confluence long-running task",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_long_task_status(
        &self,
        Parameters(params): Parameters<ConfluenceLongTaskStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            to_yaml(&api.get_long_task(&params.task_id).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list who watches a Confluence page or space.
    #[tool(
        description = "List who watches a Confluence page or blog post (`content_id`) or a space \
                       (`space`, a key); give exactly one, as in `{\"content_id\": \"12345678\", \
                       \"include_space\": true}`. A page's listing holds the watches of the page \
                       itself; `include_space: true` adds the watchers of its space, whom \
                       Confluence also notifies. Returns YAML with `total`, the number of entries, \
                       and `watchers` (`account_id`, `display_name`, `account_type`, and \
                       `watches`: `page` or `space`; a user who watches both is listed once for \
                       each). If the answer is cut short, call again with `offset` set to the \
                       entries received whole. Email addresses are left out unless \
                       `include_email: true`. To ask about one user, or a label (Confluence lists \
                       no watchers of one), use `confluence_watcher_status`. Not supported on \
                       Server and Data Center. Mirrors `jiraiya confluence watcher list`.",
        annotations(
            title = "List Confluence watchers",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_watcher_list(
        &self,
        Parameters(params): Parameters<ConfluenceWatcherListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            list_watchers_yaml(&ConfluenceApi::new(client), &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: report whether a user watches a Confluence page, space or label.
    #[tool(
        description = "Report whether a user watches a Confluence page (`content_id`), space \
                       (`space`, a key) or label (`label`, a name); give exactly one. \
                       `account_id` defaults to the authenticated user; on Server and Data \
                       Center it is a user name or `key:` and a user key, and labels cannot \
                       be watched. Returns YAML `{watching: bool}`. Mirrors `jiraiya confluence watcher status`.",
        annotations(
            title = "Check Confluence watcher",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_watcher_status(
        &self,
        Parameters(params): Parameters<ConfluenceWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            let status = api
                .watch_status(params.target()?, params.account_id.as_deref())
                .await?;
            to_yaml(&status)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: add a watcher to a Confluence page, space or label.
    #[tool(
        description = "Add a watcher to a Confluence page (`content_id`), space (`space`, a \
                       key; notifies of every new or changed page there) or label (`label`, a \
                       name); give exactly one. `account_id` defaults to the authenticated \
                       user; on Server and Data Center it is a user name or `key:` and a user \
                       key, and labels cannot be watched. Returns YAML `{watching: true}`. Mirrors \
                       `jiraiya confluence watcher add`.",
        annotations(
            title = "Add Confluence watcher",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_watcher_add(
        &self,
        Parameters(params): Parameters<ConfluenceWatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            api.add_watcher(params.target()?, params.account_id.as_deref())
                .await?;
            to_yaml(&serde_json::json!({ "watching": true }))
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: remove a watcher from a Confluence page, space or label.
    #[tool(
        description = "Remove a watcher from a Confluence page (`content_id`), space \
                       (`space`, a key) or label (`label`, a name); give exactly one. \
                       `account_id` defaults to the authenticated user (on Server and Data \
                       Center a user name or `key:` and a user key). Requires \
                       `confirm: true`. Returns YAML `{watching: false}`. Set `dry_run: true` \
                       (no `confirm` needed) to read the watch and return the request that \
                       would be sent (`outcome`, method, path), or `changed: false` when there \
                       is no watch to remove, without removing it. Mirrors \
                       `jiraiya confluence watcher remove` (and `--dry-run`).",
        annotations(
            title = "Remove Confluence watcher",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_watcher_remove(
        &self,
        Parameters(params): Parameters<ConfluenceWatcherRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            remove_watcher_result(
                &api,
                params.watch.target()?,
                params.watch.account_id.as_deref(),
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show a Confluence page's restrictions.
    #[tool(
        description = "Show who may view and edit a restricted Confluence page, blog post or \
                       folder. Returns YAML with `id`, `type`, `title` and `restrictions`: per \
                       `operation` (`read` restricts viewing, `update` editing) the `users` \
                       (`account_id`, `display_name`, `account_type`) and `groups` (`id`, \
                       `name`) named; with none it is not restricted on the content itself. \
                       With `inherited: true`, `inherited` lists each ancestor that has a view \
                       restriction, from the top of the space down (`id`, `type`, `title`, \
                       `users`, `groups`): view restrictions pass down to everything under a \
                       page or folder, edit restrictions do not, and to view the content a \
                       user must be named, directly or through a group, by its own `read` \
                       restriction, if it has one, and by every inherited one. Space \
                       permissions are not shown. \
                       Email addresses are left out unless `include_email: true`. Mirrors \
                       `jiraiya confluence restriction get`.",
        annotations(
            title = "Show Confluence page restrictions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_restriction_get(
        &self,
        Parameters(params): Parameters<ConfluenceRestrictionGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            let options = RestrictionReadOptions {
                inherited: params.inherited,
                include_email: params.include_email,
            };
            let restrictions = api
                .get_content_restrictions(&params.content_id, options)
                .await?;
            to_yaml(&restrictions)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: grant a user/group a restriction for an operation.
    #[tool(
        description = "Grant a user or group a read/update restriction on a Confluence page, blog \
                       post or folder. `operation` is `\"read\"` or `\"update\"`; supply exactly one of \
                       `account_id` or `group`. `group` is a group ID or name; a name is \
                       looked up, and must match exactly one group (find it with \
                       `confluence_group_search`). Keeps the caller from being shut out: \
                       where the operation has no user or group yet and another is named, \
                       the caller is granted it first, and the first `read` restriction on \
                       content not restricted for editing grants the caller `update` first, \
                       since someone a view restriction names can edit only if an edit \
                       restriction names them too. Reads the caller and the content's \
                       restrictions before granting, and looks up a user named other than \
                       the caller where the caller is granted ahead of them. \
                       Returns YAML `{status: ok}`, plus `group: {id, name}` for a group and \
                       a `message` when the caller was granted something too; when already \
                       named nothing is sent, and the result adds `changed: false` and a \
                       `message`. Set `dry_run: true` to make the same reads and return \
                       the `outcome` and the `requests` that would be sent, or \
                       `changed: false`, without granting anything. Mirrors \
                       `jiraiya confluence restriction grant` (and `--dry-run`).",
        annotations(
            title = "Grant Confluence page restriction",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_restriction_grant(
        &self,
        Parameters(params): Parameters<ConfluenceRestrictionSubjectParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            grant_restriction_result(
                &api,
                &params.content_id,
                &params.operation,
                params.account_id.as_deref(),
                params.group.as_deref(),
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: revoke a user/group restriction for an operation.
    #[tool(
        description = "Revoke a user's or group's read/update restriction on a Confluence page, \
                       blog post or folder. `operation` is `\"read\"` or `\"update\"`; supply \
                       exactly one of `account_id` or `group`. `group` is a group ID or name; \
                       a name is looked up, and must match exactly one group. Revoking can \
                       widen who sees or edits the content: requires `confirm: true`. Reads \
                       what the content is and its current restrictions first, fails for \
                       content in the trash, whose restrictions Confluence does not give, and \
                       refuses to revoke `read` from a user or group that also holds `update` \
                       on content that would stay view-restricted (revoke `update` first). \
                       Returns YAML `{status: ok}`, plus `group: {id, name}` for a group; when \
                       the restriction is not in place nothing is sent, and the result adds \
                       `changed: false` and a `message`. \
                       Set `dry_run: true` (no `confirm` needed) to make the same read and \
                       return the request that would be sent (`outcome`, method, path), or \
                       `changed: false` when the restriction is not in place, without \
                       revoking anything. Mirrors `jiraiya confluence restriction revoke` \
                       (and `--dry-run`).",
        annotations(
            title = "Revoke Confluence page restriction",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_restriction_revoke(
        &self,
        Parameters(params): Parameters<ConfluenceRestrictionRevokeParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            revoke_restriction_result(
                &api,
                &params.content_id,
                &params.operation,
                params.account_id.as_deref(),
                params.group.as_deref(),
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show the general access and specific access of content.
    #[tool(
        description = "Show the general access of a Confluence page, blog post, folder, \
                       whiteboard or database, and who is listed in its specific access. \
                       Returns YAML with `id`, `type`, `general_access` (`open`, \
                       `edit-restricted`: only those listed with `update` may edit, or \
                       `view-restricted`: only those listed may view or edit), `set_at` and \
                       `set_by` for a restriction, and `specific_access`: per entry \
                       `operation` (`read` view; `update` view and edit), `principal_type` \
                       (`user` or `group`) and `principal_id`, with no names or email \
                       addresses. Entries stay listed while general access leaves them \
                       without effect, and `confluence_restriction_get`, which names users \
                       and groups, leaves those out. Neither includes what is inherited from \
                       ancestors, and space permissions are not shown. Confluence Cloud \
                       only. Mirrors `jiraiya confluence access get`.",
        annotations(
            title = "Show Confluence content access",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_access_get(
        &self,
        Parameters(params): Parameters<ConfluenceAccessGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            to_yaml(&api.get_content_access(&params.content_id).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: check the authenticated user's permitted operations on Confluence
    /// content or a space.
    #[tool(
        description = "Check what operations the authenticated user is permitted to perform on \
                       a Confluence content item (`content_id`: page, blog post, folder, \
                       whiteboard, database, or Smart Link) or a space (`space`: key or \
                       numeric ID); give exactly one. Optionally pass `operations` (each \
                       `<operation>` or `<operation>:<target_type>`, e.g. `[\"update\", \
                       \"delete\"]` or `[\"create:page\"]`) to evaluate `checks` and \
                       `all_allowed` alongside the full `operations` list Confluence reports. \
                       Confluence Cloud only. Mirrors `jiraiya confluence permissions`.",
        annotations(
            title = "Check Confluence permissions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_permissions(
        &self,
        Parameters(params): Parameters<ConfluencePermissionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let target =
                crate::atlassian::confluence_api::ConfluencePermissionTarget::from_options(
                    params.content_id.as_deref(),
                    params.space.as_deref(),
                )?;
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            let ops = params.operations.unwrap_or_default();
            to_yaml(&api.get_permissions(&target, &ops).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: set the general access of content.
    #[tool(
        description = "Set the general access of a Confluence page, blog post, folder, \
                       whiteboard or database to `open`, `edit-restricted` or \
                       `view-restricted`. The users and groups listed in its specific access \
                       stay. Confluence refuses a change that would remove your own edit \
                       access, and this tool cannot override that: before restricting, list \
                       yourself, or a group you are in, with `update` \
                       (`confluence_access_grant`). Changes who may reach the content: \
                       requires `confirm: true`. Reads the general access first; when it is \
                       already what is asked nothing is sent, and the result has \
                       `changed: false` and a `message`. Returns YAML `{status: ok}` with \
                       `id`, `type`, `general_access` and `previous`. Set `dry_run: true` (no \
                       `confirm` needed) to return the request that would be sent instead. \
                       Mirrors `jiraiya confluence access set` (and `--dry-run`).",
        annotations(
            title = "Set Confluence general access",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_access_set(
        &self,
        Parameters(params): Parameters<ConfluenceAccessSetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            set_general_access_result(
                &api,
                &params.content_id,
                &params.general_access,
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: list a user or group in the specific access of content.
    #[tool(
        description = "List a user or group in the specific access of a Confluence page, blog \
                       post, folder, whiteboard or database, or change how it is listed. Each \
                       is listed once: `operation` `\"update\"` lets it view and edit, \
                       `\"read\"` view only, so `read` takes editing from one listed with \
                       `update`. Supply exactly one of `account_id` or `group` (a group ID or \
                       name). General access is not changed: `note` says when it leaves the \
                       entry without effect. Confluence refuses a change that would remove \
                       your own edit access. Returns YAML `{status: ok}`, with `previous` \
                       when it was listed otherwise and `group: {id, name}` for a group; when \
                       already listed that way nothing is sent, and the result has \
                       `changed: false` and a `message`. Mirrors \
                       `jiraiya confluence access grant`.",
        annotations(
            title = "Grant Confluence specific access",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_access_grant(
        &self,
        Parameters(params): Parameters<ConfluenceAccessGrantParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            grant_access_result(
                &api,
                &params.content_id,
                &params.operation,
                params.account_id.as_deref(),
                params.group.as_deref(),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Tool: take a user or group off the specific access of content.
    #[tool(
        description = "Take a user or group off the specific access of a Confluence page, blog \
                       post, folder, whiteboard or database. Supply exactly one of \
                       `account_id` or `group` (a group ID or name). General access is not \
                       changed. Confluence refuses a removal that would take your own edit \
                       access away. Requires `confirm: true`. Reads how it is listed first. \
                       Returns YAML `{status: ok}` with `removed` (how it was listed), plus \
                       `group: {id, name}` for a group; when it is not listed nothing is \
                       sent, and the result has `changed: false` and a `message`. Set \
                       `dry_run: true` (no `confirm` needed) to return the request that would \
                       be sent instead. Mirrors `jiraiya confluence access revoke` (and \
                       `--dry-run`).",
        annotations(
            title = "Revoke Confluence specific access",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_access_revoke(
        &self,
        Parameters(params): Parameters<ConfluenceAccessRevokeParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            revoke_access_result(
                &api,
                &params.content_id,
                params.account_id.as_deref(),
                params.group.as_deref(),
                params.confirm,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: recursively download a Confluence page tree.
    #[tool(
        description = "Recursively download a Confluence page or an entire space into a directory. \
                       Either `id` (root page or folder) or `space` (space key) must be \
                       provided. With `blog: true`, `id` is a blog post's, downloaded on its own \
                       with its attachments if asked. Existing files are backed up before being replaced; see \
                       `on_conflict`. The old files of a page renamed or moved since an \
                       earlier download into the directory are moved under its `.backups/` \
                       (`skip` leaves them); `old_copies` in the result says what became of \
                       them. \
                       `format: \"html\"` writes pages to open in a browser instead, linked to \
                       each other, with an `index.html` listing them (PDF and Word are not \
                       offered: Confluence Cloud has no API for them). \
                       Set `include_attachments: true` to also fetch each page's attachment \
                       binaries into an `attachments/` subdirectory beside its content file. \
                       Set `resume: true`, with the `output_dir` of an earlier download, to \
                       skip the pages already there (changes made to them since are not \
                       fetched; `skipped_by_resume` counts and marks them) and restore deleted \
                       ones; a `manifest.json` that holds something else resumes nothing, with a \
                       warning, and one that is a symbolic link, or is not a regular file, is \
                       refused. \
                       Pages inside folders are included. Fails if any page could not be \
                       downloaded or any children could not be listed. \
                       Returns a YAML summary of the downloaded pages. To read a single \
                       page's body instead (no files written), use `confluence_read`. \
                       Mirrors `jiraiya confluence download`.",
        annotations(
            title = "Download Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_download(
        &self,
        Parameters(params): Parameters<ConfluenceDownloadParams>,
    ) -> Result<CallToolResult, McpError> {
        let summary =
            run_confluence_download(params, reads_jira(&self.tool_access), &TaskCall::current())
                .await
                .map_err(tool_error_or_cancelled)?;
        Ok(build_truncated_result(summary))
    }

    /// Lists children of a Confluence page, or top-level pages in a space,
    /// with optional recursion.
    #[tool(
        description = "List children of a Confluence page (pass `id`, e.g. \"12345678\"), or top-level \
                       pages in a space (pass `space`, e.g. \"ENG\") — `id` and `space` are mutually \
                       exclusive. Folders, whiteboards and other content that can hold pages are \
                       listed too, with a `type` field; entries without one are pages. Supports \
                       optional recursion with a max depth, so this is the tool for walking a page \
                       hierarchy. To enumerate EVERY page in a space (flat, with status/sort \
                       filters and cursor pagination) use `confluence_space_pages` instead. Mirrors \
                       `jiraiya confluence children`.",
        annotations(
            title = "List Confluence child pages",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_children(
        &self,
        Parameters(params): Parameters<ConfluenceChildrenParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = fetch_children_yaml(
            &api,
            params.id.as_deref(),
            params.space.as_deref(),
            params.recursive.unwrap_or(false),
            params.max_depth.unwrap_or(0),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Lists version history (metadata only) for a Confluence page or blog post.
    #[tool(
        description = "List version history (metadata only) for a Confluence page, or a \
                       blog post with `blog: true`. \
                       Returns version number, timestamp, author, edit \
                       message, and minor-edit flag for each version, newest-first. \
                       The author is an account ID on Confluence Cloud (resolve it to \
                       a display name with `confluence_user_get`) and a user name on \
                       Server/Data Center. Does NOT fetch version bodies — use \
                       `confluence_read` (`confluence_blog_read` for a blog post) with \
                       `version` for content. `since` filters to versions at or \
                       after a numeric version (\"5\") or ISO 8601 date \
                       (\"2026-01-01T00:00:00Z\"). `limit` defaults to 20; `0` means \
                       unlimited. Mirrors `jiraiya confluence history`.",
        annotations(
            title = "List Confluence version history",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_history(
        &self,
        Parameters(params): Parameters<ConfluenceHistoryParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = fetch_history_yaml(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            params.since.as_deref(),
            params.limit.unwrap_or(20),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Lists comments on a Confluence page or blog post.
    #[tool(
        description = "List comments on a Confluence page, or a blog post with \
                       `blog: true` (auto-paginated). \
                       `kind` selects \"footer\", \"inline\", or \"all\" (default — \
                       both kinds merged and sorted by creation time). `limit` of 0 \
                       returns every comment; the default is 25, and a leading YAML \
                       comment says when some are left out. Each comment's `body` is \
                       rendered as JFM markdown by default (`format: \"jfm\"`), or the \
                       raw ADF JSON as `body_adf` when `format: \"adf\"`; a body that \
                       cannot be rendered as JFM omits `body`, sets `body_unrendered` \
                       (why), and adds a warning. Each comment has its \
                       original `author` and `created` time, its `version`, \
                       `updated`/`updated_by` once edited, and Confluence's \
                       `resolution_status`. Inline comments include their \
                       `inline_marker_ref` (left out for one anchored to no text) \
                       and `inline_original_selection` (the \
                       highlight as Confluence stores it, which it can rewrite on a \
                       page edit); note that inline-comment \
                       anchors do NOT follow text edits — use `confluence_comment_audit` \
                       to detect drift and `confluence_comment_reanchor` to fix it. \
                       Comment authors are returned as Atlassian account IDs \
                       (e.g. `557058:...`) — resolve them to display names with \
                       `confluence_user_get` (pass every distinct author ID in one \
                       call). On Confluence Server and Data Center pass `format: \"storage\"` for each body as it is (`body_storage`). \
                       Mirrors `jiraiya confluence comment list`.",
        annotations(
            title = "List Confluence comments",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_list(
        &self,
        Parameters(params): Parameters<ConfluenceCommentListParams>,
    ) -> Result<CallToolResult, McpError> {
        let kind = CommentKindSelector::parse(params.kind.as_deref()).map_err(tool_error)?;
        if confluence_storage::is_storage(params.format.as_deref()) {
            let (client, _url) = create_client().map_err(tool_error)?;
            let yaml = confluence_storage::list_comments(
                &ConfluenceApi::new(client),
                ConfluenceContentType::from_blog_flag(params.blog),
                &params.id,
                kind.into(),
                params.limit.unwrap_or(25),
            )
            .await
            .map_err(tool_error)?;
            return Ok(build_truncated_result(yaml));
        }
        let format = parse_format(params.format.as_deref()).map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_comments_yaml(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            kind,
            params.limit.unwrap_or(25),
            format,
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Posts a footer comment to a Confluence page or blog post.
    #[tool(
        description = "Post a markdown comment to a Confluence page as a page-level \
                       footer comment (to a blog post with `blog: true`). The content is converted to ADF before posting. \
                       Media whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`) \
                       is refused unless `unlink_media: true`: Confluence would store it as \
                       `UNKNOWN_ATTACHMENT`, a broken reference. \
                       Supply the body as `content` (inline) OR `content_path` (a filesystem \
                       path the server reads) — not both. \
                       A blank body (no content, or only empty \
                       paragraphs and whitespace) is refused before anything is sent. \
                       `![alt](attachment:<id or filename>)` in the body embeds an attachment of \
                       the page as an image (an unknown one fails before anything is sent); with \
                       `upload_images: true` an image given by a local path (relative to \
                       `content_path`'s directory) is uploaded to the page and embedded, reusing \
                       an attachment of the same name and size. \
                       For inline (anchored) comments, use \
                       `confluence_comment_add_inline`. Returns YAML with the content's `id` \
                       and the new comment's `comment_id`. On Confluence Server and Data Center pass `format: \"storage\"`: the body is sent as it is. \
                       Mirrors \
                       `jiraiya confluence comment add`.",
        annotations(
            title = "Add Confluence comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_add(
        &self,
        Parameters(params): Parameters<ConfluenceCommentAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        if confluence_storage::is_storage(params.format.as_deref()) {
            let yaml = async {
                confluence_storage::refuse_converted_params(&[
                    (params.unlink_media, "unlink_media"),
                    (params.upload_images, "upload_images"),
                ])?;
                check_comment_body_storage(&content)?;
                let api = ConfluenceApi::new(create_client()?.0);
                let content_type = ConfluenceContentType::from_blog_flag(params.blog);
                confluence_storage::add_comment(&api, content_type, &params.id, &content).await
            }
            .await
            .map_err(tool_error)?;
            return Ok(write_result(false, yaml));
        }
        confluence_storage::require_jfm(params.format.as_deref()).map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let content_type = ConfluenceContentType::from_blog_flag(params.blog);
        let content = {
            let (api, params_ref) = (&api, &params);
            embed_page_images(
                ConfluenceAttachmentStore::new(api, &params.id).of_type(content_type),
                content,
                params.content_path.as_deref(),
                params.upload_images,
                false,
                |preview| async move {
                    let id = params_ref.id.as_str();
                    let write = CommentWrite::Add(content_type, id);
                    comment_body(&preview, write, params_ref.unlink_media)?;
                    let read = api.content(content_type).get_content(id).await;
                    api.hint_content_type(read, content_type, id, BLOG_FLAG_MCP)
                        .await
                        .map(drop)
                },
            )
            .await
            .map_err(tool_error)?
        };
        let yaml = add_comment_result(
            &api,
            content_type,
            &params.id,
            &content,
            params.unlink_media,
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.content_path.as_deref(), "content"))
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Posts an inline (anchored) comment to a Confluence page or blog post.
    #[tool(
        description = "Post a markdown comment anchored to a text selection on a \
                       Confluence page, or a blog post with `blog: true` (an inline \
                       comment). For a page-level comment not tied \
                       to any text, use `confluence_comment_add` instead. \
                       Supply the body as `content` (inline) OR `content_path` (a filesystem \
                       path the server reads) — not both. \
                       A blank body (no content, or only empty \
                       paragraphs and whitespace) is refused before anything is sent. \
                       `![alt](attachment:<id or filename>)` embeds an attachment of the page as \
                       an image, and `upload_images: true` uploads and embeds images given by a \
                       local path, as for `confluence_comment_add`. \
                       `anchor_text` must match the on-page text \
                       exactly; if it appears multiple times, pass `match_index` \
                       (1-based) to pick which occurrence. Errors if the anchor \
                       does not match or `match_index` is out of range. Media whose \
                       attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`) is refused \
                       unless `unlink_media: true`. Returns YAML with \
                       the content's `id` and the new comment's `comment_id`. Mirrors \
                       `jiraiya confluence comment add-inline`.",
        annotations(
            title = "Add Confluence inline comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_add_inline(
        &self,
        Parameters(params): Parameters<ConfluenceCommentAddInlineParams>,
    ) -> Result<CallToolResult, McpError> {
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let content_type = ConfluenceContentType::from_blog_flag(params.blog);
        let content = {
            let (api, params_ref) = (&api, &params);
            embed_page_images(
                ConfluenceAttachmentStore::new(api, &params.id).of_type(content_type),
                content,
                params.content_path.as_deref(),
                params.upload_images,
                false,
                |preview| async move {
                    let id = params_ref.id.as_str();
                    let write = CommentWrite::Add(content_type, id);
                    comment_body(&preview, write, params_ref.unlink_media)?;
                    let anchor = api
                        .resolve_anchor_in(
                            content_type,
                            id,
                            &params_ref.anchor_text,
                            params_ref.match_index,
                        )
                        .await;
                    api.hint_content_type(anchor, content_type, id, BLOG_FLAG_MCP)
                        .await
                        .map(drop)
                },
            )
            .await
            .map_err(tool_error)?
        };
        let yaml = add_inline_comment_result(
            &api,
            content_type,
            &params.id,
            &content,
            &params.anchor_text,
            params.match_index,
            params.unlink_media,
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.content_path.as_deref(), "content"))
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Edits an existing Confluence comment's body.
    #[tool(
        description = "Edit an existing Confluence comment's body (by `comment_id` from \
                       `confluence_comment_list`). `kind` must be \"footer\" or \"inline\"; a \
                       comment of the other kind is refused. The \
                       new body replaces the current text; supply it as `content` (inline) OR \
                       `content_path` (a filesystem path the server reads) — not both. A blank \
                       body (no content, or only empty paragraphs and whitespace) is refused \
                       before anything is sent. To embed images as for \
                       `confluence_comment_add` (`attachment:` references, `upload_images`), \
                       pass `page_id`, the page or blog post the comment is on; \
                       another ID is refused before anything is uploaded. Pass \
                       the comment's `version` as `expected_version` to fail instead of \
                       overwriting a change made since you read it. A body holding media \
                       whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`, as \
                       listed while it is in the trash) is refused unless `unlink_media: \
                       true`, which unlinks it for good. Returns YAML. On Confluence Server and Data Center pass `format: \"storage\"`: the body is sent as it is. \
                       Mirrors \
                       `jiraiya confluence comment edit`.",
        annotations(
            title = "Edit Confluence comment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_edit(
        &self,
        Parameters(params): Parameters<ConfluenceCommentEditParams>,
    ) -> Result<CallToolResult, McpError> {
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        let kind = parse_comment_kind(&params.kind).map_err(tool_error)?;
        if confluence_storage::is_storage(params.format.as_deref()) {
            let yaml = async {
                confluence_storage::refuse_converted_params(&[
                    (params.unlink_media, "unlink_media"),
                    (params.upload_images, "upload_images"),
                    (params.page_id.is_some(), "page_id"),
                ])?;
                check_comment_body_storage(&content)?;
                let api = ConfluenceApi::new(create_client()?.0);
                confluence_storage::edit_comment(
                    &api,
                    &params.comment_id,
                    kind,
                    &content,
                    params.expected_version,
                )
                .await
            }
            .await
            .map_err(tool_error)?;
            return Ok(write_result(false, yaml));
        }
        confluence_storage::require_jfm(params.format.as_deref()).map_err(tool_error)?;
        require_page_for_images(params.page_id.as_deref(), &content, params.upload_images)
            .map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let content = match params.page_id.as_deref() {
            Some(page_id) if has_embeddable_images(&content, params.upload_images) => {
                let content_type = api
                    .check_comment_update_images(
                        &params.comment_id,
                        kind,
                        params.expected_version,
                        page_id,
                    )
                    .await
                    .map_err(tool_error)?;
                let params_ref = &params;
                embed_page_images(
                    ConfluenceAttachmentStore::new(&api, page_id).of_type(content_type),
                    content,
                    params.content_path.as_deref(),
                    params.upload_images,
                    false,
                    |preview| async move {
                        let write = CommentWrite::Edit(kind, &params_ref.comment_id);
                        comment_body(&preview, write, params_ref.unlink_media).map(drop)
                    },
                )
                .await
                .map_err(tool_error)?
            }
            _ => content,
        };
        let yaml = edit_comment_result(
            &api,
            &params.comment_id,
            kind,
            &content,
            params.expected_version,
            params.unlink_media,
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.content_path.as_deref(), "content"))
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Deletes a Confluence comment.
    #[tool(
        description = "Delete a Confluence comment (by `comment_id` from \
                       `confluence_comment_list`). `kind` must be \"footer\" or \"inline\"; a \
                       comment of the other kind is refused. A comment with replies is refused \
                       too, naming them, unless `orphan_replies: true`: Cloud keeps the \
                       replies, moving those of a footer comment up a level (to the comment it \
                       replied to, or to the top) and making those of an inline comment \
                       separate inline comments anchored to no text; on Server and Data Center \
                       they may be deleted too. Cloud takes no highlight mark of a deleted \
                       inline comment out of the body, though page view no longer shows it. \
                       Irreversible: pass `confirm: true` to authorise — without it the tool \
                       refuses and makes no API call. Returns YAML, whose `message` names such \
                       a mark's `annotation-id`, with a `warnings` key naming any replies left \
                       behind. Set `dry_run: true` (no `confirm` needed) to read the comment \
                       and its replies and return what would be deleted (`outcome`, method, \
                       path), or the reason it would be refused, without deleting anything. \
                       Mirrors `jiraiya confluence comment delete` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence comment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_delete(
        &self,
        Parameters(params): Parameters<ConfluenceCommentDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let kind = parse_comment_kind(&params.kind).map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = delete_comment_result(
            &api,
            &params.comment_id,
            kind,
            params.orphan_replies,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(warned_write_result(params.dry_run, yaml))
    }

    /// Resolves an inline Confluence comment.
    #[tool(
        description = "Resolve an inline Confluence comment (by `comment_id` from \
                       `confluence_comment_list`). Inline comments only, and only the comment \
                       that starts a thread, not a reply: a footer comment or a reply is \
                       refused. Returns YAML. Mirrors `jiraiya confluence comment resolve`.",
        annotations(
            title = "Resolve Confluence inline comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_resolve(
        &self,
        Parameters(params): Parameters<ConfluenceCommentResolveParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = set_comment_resolved_result(&api, &params.comment_id, true)
            .await
            .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Reopens a resolved inline Confluence comment.
    #[tool(
        description = "Reopen a resolved inline Confluence comment (by `comment_id` from \
                       `confluence_comment_list`). Inline comments only, and only the comment \
                       that starts a thread, not a reply: a footer comment or a reply is \
                       refused. Returns YAML. Mirrors `jiraiya confluence comment reopen`.",
        annotations(
            title = "Reopen Confluence inline comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_reopen(
        &self,
        Parameters(params): Parameters<ConfluenceCommentResolveParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = set_comment_resolved_result(&api, &params.comment_id, false)
            .await
            .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Replies to a Confluence footer or inline comment.
    #[tool(
        description = "Reply to a Confluence footer or inline comment (by `comment_id` from \
                       `confluence_comment_list` or `confluence_comment_replies`). `kind` must \
                       be \"footer\" or \"inline\", the kind of the comment replied to; a wrong \
                       `kind` is refused before anything is posted. Supply the body as \
                       `content` (inline) OR `content_path` (a filesystem path the server \
                       reads) — not both. A blank body (no content, or only empty \
                       paragraphs and whitespace) is refused before anything is sent. \
                       To embed images as for `confluence_comment_add` (`attachment:` \
                       references, `upload_images`), pass `page_id`, the page or blog post the \
                       comment is on; another ID is refused before anything is uploaded. \
                       A footer reply to a reply nests under it; an inline \
                       reply to a reply joins the thread's first comment. A reply to a resolved \
                       inline thread leaves it resolved. Media whose attachment Confluence cannot find \
                       (`id=UNKNOWN_MEDIA_ID`) is refused unless `unlink_media: true`. \
                       Returns YAML with the new comment's `id` (absent, with a note in \
                       `message`, if Confluence did not name it) and the \
                       `parent_comment_id` it was attached to. On Confluence Server and Data Center pass `format: \"storage\"`: the body is sent as it is. An inline comment cannot be replied to there. \
                       Mirrors \
                       `jiraiya confluence comment reply`.",
        annotations(
            title = "Reply to Confluence comment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_reply(
        &self,
        Parameters(params): Parameters<ConfluenceCommentReplyParams>,
    ) -> Result<CallToolResult, McpError> {
        let kind = parse_comment_kind(&params.kind).map_err(tool_error)?;
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        if confluence_storage::is_storage(params.format.as_deref()) {
            let yaml = async {
                confluence_storage::refuse_converted_params(&[
                    (params.unlink_media, "unlink_media"),
                    (params.upload_images, "upload_images"),
                    (params.page_id.is_some(), "page_id"),
                ])?;
                check_comment_body_storage(&content)?;
                let api = ConfluenceApi::new(create_client()?.0);
                confluence_storage::reply(&api, &params.comment_id, kind, &content).await
            }
            .await
            .map_err(tool_error)?;
            return Ok(write_result(false, yaml));
        }
        confluence_storage::require_jfm(params.format.as_deref()).map_err(tool_error)?;
        require_page_for_images(params.page_id.as_deref(), &content, params.upload_images)
            .map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let content = match params.page_id.as_deref() {
            Some(page_id) if has_embeddable_images(&content, params.upload_images) => {
                let content_type = api
                    .check_comment_reply_images(&params.comment_id, kind, page_id)
                    .await
                    .map_err(tool_error)?;
                let params_ref = &params;
                embed_page_images(
                    ConfluenceAttachmentStore::new(&api, page_id).of_type(content_type),
                    content,
                    params.content_path.as_deref(),
                    params.upload_images,
                    false,
                    |preview| async move {
                        let write = CommentWrite::Reply(kind, &params_ref.comment_id);
                        comment_body(&preview, write, params_ref.unlink_media).map(drop)
                    },
                )
                .await
                .map_err(tool_error)?
            }
            _ => content,
        };
        let yaml = reply_comment_result(
            &api,
            &params.comment_id,
            kind,
            &content,
            params.unlink_media,
        )
        .await
        .map_err(|err| name_blank_comment_file(err, params.content_path.as_deref(), "content"))
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Lists the replies of a Confluence comment.
    #[tool(
        description = "List the replies (child comments) of a Confluence comment. \
                       `kind` must be \"footer\" or \"inline\" — Confluence stores \
                       reply chains on kind-specific endpoints, so the caller must \
                       commit to one, and a comment of the other kind, or none, is refused \
                       rather than listed as having no replies. A footer reply to a reply nests under it, so footer \
                       replies are listed at every depth, each followed by its own replies; \
                       `max_depth` (0 = every level, the default; 1 = direct replies only) \
                       limits the walk, which costs a request per reply and stops at \
                       `limit`. Each reply's \
                       `parent_comment_id` names the comment it answers, and its `body` is \
                       rendered as JFM markdown by default (`format: \"jfm\"`), or the raw \
                       ADF JSON as `body_adf` when `format: \"adf\"`; a body that cannot be \
                       rendered as JFM omits `body`, sets `body_unrendered` (why), and adds \
                       a warning. `limit` of 0 \
                       returns every reply. Mirrors `jiraiya confluence comment replies`.",
        annotations(
            title = "List Confluence comment replies",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_replies(
        &self,
        Parameters(params): Parameters<ConfluenceCommentRepliesParams>,
    ) -> Result<CallToolResult, McpError> {
        let kind = parse_comment_kind(&params.kind).map_err(tool_error)?;
        let format = parse_format(params.format.as_deref()).map_err(tool_error)?;
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_comment_replies_yaml(
            &api,
            &params.comment_id,
            kind,
            params.max_depth.unwrap_or(0),
            params.limit.unwrap_or(25),
            format,
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Audits inline comments on a page or blog post for anchor drift.
    #[tool(
        description = "Audit every inline comment on a Confluence page, or a blog post with \
                       `blog: true`, for anchor drift. \
                       Inline-comment anchors do NOT follow text edits: when the annotated text \
                       is rewritten, Confluence leaves the mark on whatever original characters \
                       survive, so comments end up torn across fragments, slid onto unrelated \
                       text, or dropped. This compares each comment's currently-anchored text \
                       against the reviewer's original highlight (read from the version \
                       the comment was made on) and returns YAML with a per-comment \
                       `resolution_status` and `status` \
                       (`ok`/`torn`/`mark_lost`/`drifted`/`unanchored`), the original vs. \
                       current anchored text, and a `suggested_new_anchor` for drifted comments. \
                       An `unanchored` comment has no marker, such as a reply left behind when \
                       the first comment of its thread is deleted, and cannot be re-anchored; \
                       its original highlight is the one Confluence stores on it, if any. \
                       Read-only — fix drift with `confluence_comment_reanchor`. Mirrors \
                       `jiraiya confluence comment audit`.",
        annotations(
            title = "Audit Confluence inline comments",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_audit(
        &self,
        Parameters(params): Parameters<ConfluenceCommentAuditParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = audit_comments_yaml(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Moves an inline comment's anchor to a new text run.
    #[tool(
        description = "Move an inline comment's anchor to a new run of text in a Confluence page's \
                       current ADF (a blog post's with `blog: true`), then write it back in one \
                       update — the fix for a comment \
                       flagged as `drifted`/`mark_lost` by `confluence_comment_audit`. Pass the \
                       inline `comment_id` (that of the comment that starts the thread: a \
                       footer comment or a reply is refused, and so is a comment the audit \
                       reports as `unanchored`) and the exact `anchor_text` to \
                       move it to; \
                       `match_index` (1-based) disambiguates when the text occurs more than once. \
                       The anchor may span multiple runs (e.g. a phrase split by bold) but not a \
                       block boundary. Operates entirely on ADF — it never round-trips through JFM, \
                       which would discard the annotation marks. Unchanged media on the page \
                       whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`) keeps \
                       its original `ri:attachment` from storage format; unknown media whose \
                       stored reference is already broken is refused. A published page or blog post whose \
                       draft in the Confluence editor differs from it, and may hold unpublished \
                       changes, is refused too unless `overwrite_editor_draft: true` (ask the \
                       user first). Set `dry_run: true` to validate \
                       and preview the move without writing. Mirrors \
                       `jiraiya confluence comment reanchor`.",
        annotations(
            title = "Re-anchor Confluence inline comment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_comment_reanchor(
        &self,
        Parameters(params): Parameters<ConfluenceCommentReanchorParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = reanchor_comment_result(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            &params.comment_id,
            &params.anchor_text,
            params.match_index,
            params.overwrite_editor_draft,
            params.dry_run,
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Lists labels on a Confluence page or blog post.
    #[tool(
        description = "List labels on a Confluence page or blog post (auto-paginated); \
                       `blog: true` says the `id` is a blog post's. \
                       `limit` of 0 returns every label. Mirrors \
                       `jiraiya confluence label list`.",
        annotations(
            title = "List Confluence labels",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_label_list(
        &self,
        Parameters(params): Parameters<ConfluenceLabelListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_labels_yaml(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            params.limit.unwrap_or(0),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Adds labels to a Confluence page.
    #[tool(
        description = "Add one or more labels to a Confluence page or blog post; \
                       `blog: true` says the `id` is a blog post's. A folder or other \
                       content is refused. The result names what the `id` is, gives the \
                       added `labels`, and `already_present` those it had. Mirrors \
                       `jiraiya confluence label add`.",
        annotations(
            title = "Add Confluence labels",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_label_add(
        &self,
        Parameters(params): Parameters<ConfluenceLabelAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = add_labels_result(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            &params.labels,
        )
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(false, yaml))
    }

    /// Removes labels from a Confluence page.
    #[tool(
        description = "Remove one or more labels from a Confluence page or blog post; \
                       `blog: true` says the `id` is a blog post's. Destructive \
                       operation: callers must explicitly pass `confirm: true` for the \
                       removal to proceed; otherwise the tool refuses with an error. Reads \
                       the labels first and removes only the names on the content; returns \
                       YAML `{ok, message, id, labels, not_present}` (the names removed, and \
                       those that were not there; an empty list is left out), and succeeds, \
                       sending nothing, when none is there. Set `dry_run: true` (no \
                       `confirm` needed) to read the labels and return what would be removed \
                       (`outcome`) and a request for each name there, or `changed: false` \
                       when none is, without removing any. Mirrors \
                       `jiraiya confluence label remove` (and `--dry-run`).",
        annotations(
            title = "Remove Confluence labels",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_label_remove(
        &self,
        Parameters(params): Parameters<ConfluenceLabelRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = remove_labels_result(
            &api,
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            &params.labels,
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Searches Confluence users by display name.
    #[tool(
        description = "Search Confluence users by display name. Confluence cannot search \
                       by email: use `jira_user_search` for that. `limit` of 0 \
                       returns every match; defaults to 25. Mirrors \
                       `jiraiya confluence user search`.",
        annotations(
            title = "Search Confluence users",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_user_search(
        &self,
        Parameters(params): Parameters<ConfluenceUserSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let yaml = search_users_yaml(&client, &params.query, params.limit.unwrap_or(25))
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Searches Confluence groups by name.
    #[tool(
        description = "Search Confluence groups by name: `query` matches anywhere in a name, \
                       ignoring case; omit it to list every group. Returns YAML with `groups` \
                       (`id`, `name`), `total` and `has_more`. A restriction's `group` takes \
                       either the ID or the exact name. `limit` caps the results (0 = \
                       unlimited); defaults to 25. Mirrors `jiraiya confluence group search`.",
        annotations(
            title = "Search Confluence groups",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_group_search(
        &self,
        Parameters(params): Parameters<ConfluenceGroupSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            search_groups_yaml(
                &api,
                params.query.as_deref().unwrap_or(""),
                params.limit.unwrap_or(25),
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Resolves Confluence account IDs to user records.
    #[tool(
        description = "Resolve one or more Atlassian `account_id`s (as emitted by author \
                       fields in `confluence_comment_list`, `confluence_history`, \
                       `confluence_read`, etc.) to user records — the reverse of \
                       `confluence_user_search`. Returns YAML with one entry per requested ID: \
                       `account_id`, `display_name`, `email` (when accessible), and \
                       `account_type`. Pass every distinct author ID from a batch in one call. \
                       Unknown, anonymised, or permission-denied IDs come back as a stub record \
                       with an `error` field (the batch never fails). On Server and Data \
                       Center pass user names, or `key:` and a user key; each entry then has \
                       `name` and `key` instead of `account_id`, and `display_name`. Mirrors \
                       `jiraiya confluence user get`.",
        annotations(
            title = "Get Confluence users",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_user_get(
        &self,
        Parameters(params): Parameters<ConfluenceUserGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let yaml = get_users_yaml(&client, &params.account_ids)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Uploads a file as an attachment to a Confluence page.
    #[tool(
        description = "Upload a local file as an attachment to a Confluence page or blog post \
                       (on Cloud, also one that is a draft never published). `file_path` is a \
                       path on the MCP server's filesystem (the file is streamed from disk, never \
                       fully buffered): a leading `~` names the home directory and a relative \
                       path resolves against the server's working directory. Optional `filename` \
                       overrides the stored name; `comment` is recorded as a version note; \
                       `minor_edit` (default false) marks the upload as minor. \
                       Fails without uploading if the page already has an attachment with \
                       that name in any case: `confluence_attachment_update` adds a version. \
                       Returns YAML describing the new attachment, including on Cloud its media \
                       `file_id` UUID and `jfm`, the JFM image that embeds it \
                       (`![alt](){type=file id=<file_id> collection=contentId-<page_id>}`); \
                       `![alt](attachment:<id or filename>)` also embeds it in \
                       `confluence_write` and the comment tools. \
                       Mirrors `jiraiya confluence attachment upload`.",
        annotations(
            title = "Upload Confluence attachment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_upload(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentUploadParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = upload_attachment_result(
            &api,
            &params.page_id,
            &params.file_path,
            params.filename.as_deref(),
            params.comment.as_deref(),
            params.minor_edit.unwrap_or(false),
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Uploads a new binary version of an existing attachment.
    #[tool(
        description = "Upload a new binary version of an EXISTING Confluence attachment (by \
                       `page_id` + `attachment_id` from `confluence_attachment_list`), bumping \
                       its version instead of creating a second attachment. `file_path` is a path \
                       on the MCP server's filesystem (streamed from disk), resolved as for \
                       `confluence_attachment_upload`. The attachment keeps \
                       its name unless `filename` renames it. Fails without uploading if the \
                       attachment is in the trash (restore it first, with its page if that is \
                       there too) or is not on `page_id`, or another attachment there has its \
                       current or new name. \
                       Optional `comment` / `minor_edit` as with upload. Returns YAML describing \
                       the updated attachment. Mirrors `jiraiya confluence attachment \
                       update`.",
        annotations(
            title = "Upload new Confluence attachment version",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_update(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = update_attachment_result(
            &api,
            &params.page_id,
            &params.attachment_id,
            &params.file_path,
            params.filename.as_deref(),
            params.comment.as_deref(),
            params.minor_edit.unwrap_or(false),
        )
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Lists attachments on a Confluence page (paginated).
    #[tool(
        description = "List attachments on a Confluence page (one page per call). \
                       Pass the returned `next_cursor` back as `cursor` to fetch the next \
                       page. `limit` defaults to 25; `0` returns every attachment. Mirrors \
                       `jiraiya confluence attachment list`.",
        annotations(
            title = "List Confluence attachments",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_list(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_attachments_yaml(
            &api,
            &params.page_id,
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Downloads an attachment binary by ID to disk.
    #[tool(
        description = "Download a Confluence attachment by ID to disk. Returns YAML \
                       metadata (id, title, media_type, bytes, absolute on-disk path). A \
                       leading `~` in `output_path` names the home directory and a relative \
                       path resolves against the server's working directory. If \
                       `output_path` is omitted, the file is written to a fresh temp \
                       directory; the assistant can then read it via the filesystem tool. Fails without downloading if the \
                       destination file exists, unless `overwrite` is true. Mirrors \
                       `jiraiya confluence attachment download`.",
        annotations(
            title = "Download Confluence attachment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_download(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentDownloadParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = download_attachment_yaml(
            &api,
            &params.attachment_id,
            params.output_path.as_deref(),
            params.overwrite.unwrap_or(false),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Lists Confluence spaces (paginated).
    #[tool(
        description = "List Confluence spaces (one page per call). Optional filters: \
                       `keys` (Vec<String>), `type` (common values: `global`, \
                       `personal`, `collaboration`, `knowledge_base`, `onboarding` \
                       — passed through to the API verbatim, so other \
                       template-derived types Atlassian returns are also accepted), \
                       `status` (common values: `current`, `archived`). Filters \
                       combine as AND. Pass the returned `next_cursor` back as \
                       `cursor` to fetch the next page. `limit` defaults to 25; `0` \
                       returns every space. Mirrors `jiraiya confluence space list`.",
        annotations(
            title = "List Confluence spaces",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_list(
        &self,
        Parameters(params): Parameters<ConfluenceSpaceListParams>,
    ) -> Result<CallToolResult, McpError> {
        let keys_owned: Vec<String> = params.keys.unwrap_or_default();
        let keys: Vec<&str> = keys_owned.iter().map(String::as_str).collect();

        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_spaces_yaml(
            &api,
            &keys,
            params.r#type.as_deref(),
            params.status.as_deref(),
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Reads one Confluence space in detail.
    #[tool(
        description = "Read one Confluence space by key (e.g. \"ENG\") or ID (all digits): \
                       `id`, `key`, `name`, `type`, `status`, `homepageId`, the plain-text \
                       `description`, `labels`, `createdAt`, `authorId` (an account ID), and \
                       `operations`, what the current user may do there as \
                       `{operation, targetType}` pairs (e.g. `create` on `page` or \
                       `attachment`, `administer` on `space`). Check it before creating \
                       content in a space. Mirrors `jiraiya confluence space get`.",
        annotations(
            title = "Read Confluence space",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_get(
        &self,
        Parameters(params): Parameters<ConfluenceSpaceGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            to_yaml(&api.get_space(&params.space).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Enumerates pages within a Confluence space (paginated).
    #[tool(
        description = "Enumerate ALL pages within a Confluence space (flat list, one response page per \
                       call), e.g. space \"ENG\". To walk a page hierarchy parent-by-parent instead, use \
                       `confluence_children`. \
                       Returns summary records: `id`, `title`, `status`, `parentId`, \
                       `authorId`, `createdAt` — no page bodies. \
                       Optional filters: `status` (`current`, `archived`, `trashed` or \
                       `deleted`; drafts cannot be listed) and `sort` (common values: \
                       `id`, `-id`, `title`, `-title`, `created-date`, \
                       `-created-date`, `modified-date`, `-modified-date`) — both \
                       passed through to the Confluence v2 API verbatim. Pass the \
                       returned `next_cursor` back as `cursor` to fetch the next \
                       page. `limit` defaults to 25; `0` returns every page. \
                       Mirrors `jiraiya confluence space pages`.",
        annotations(
            title = "List Confluence space pages",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_pages(
        &self,
        Parameters(params): Parameters<ConfluenceSpacePagesParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = fetch_space_pages_yaml(
            &api,
            &params.space,
            params.status.as_deref(),
            params.sort.as_deref(),
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Lists Confluence tasks (paginated).
    #[tool(
        description = "List the Confluence tasks (action items) the caller can view, one \
                       response page per call. Filters, combined as AND: `status` \
                       (`incomplete` or `complete`), `assignee`, `created_by`, `completed_by` \
                       (an account ID, or `me` for the caller), `space` (a space key), \
                       `page_id`, `blog_post_id`, and inclusive date ranges `due_from`/`due_to`, \
                       `created_from`/`created_to`, `completed_from`/`completed_to` (ISO 8601; a \
                       date alone is a whole UTC day, a timestamp without an offset is UTC). \
                       Each task has `id`, `status`, `text` (its content as one line), \
                       `assignedTo`, `dueAt`, `pageId` or `blogPostId`, `spaceId` and \
                       `localId` (the `taskItem` in the page). Pass the returned `next_cursor` \
                       back as `cursor` for the next page. `limit` defaults to 25; `0` returns \
                       every task. Mirrors `jiraiya confluence task list`.",
        annotations(
            title = "List Confluence tasks",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_task_list(
        &self,
        Parameters(params): Parameters<ConfluenceTaskListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            list_tasks_yaml(&api, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Shows one Confluence task.
    #[tool(
        description = "Fetch one Confluence task by `task_id` (the `id` from \
                       `confluence_task_list`). Returns the same fields as the listing. \
                       Mirrors `jiraiya confluence task get`.",
        annotations(
            title = "Get Confluence task",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_task_get(
        &self,
        Parameters(params): Parameters<ConfluenceTaskGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            to_yaml(&api.get_task(&params.task_id).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Completes or reopens a Confluence task.
    #[tool(
        description = "Complete or reopen a Confluence task: `status` is `complete` or \
                       `incomplete`. Only the status changes. Each change adds a version to \
                       the containing page, so a copy of the page read earlier no longer \
                       matches its version; read the page again before writing it, or the \
                       write would hit the version check (or, forced, put the old task state \
                       back). Nothing is sent when the task already has that status. Returns \
                       YAML `{task, changed}`. Needs permission to edit the containing page. \
                       Mirrors `jiraiya confluence task complete` / `task reopen`.",
        annotations(
            title = "Complete or reopen Confluence task",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_task_update(
        &self,
        Parameters(params): Parameters<ConfluenceTaskUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            let api = ConfluenceApi::new(client);
            update_task_yaml(&api, &params.task_id, &params.status).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(false, yaml))
    }

    /// Deletes an attachment by ID.
    #[tool(
        description = "Delete a Confluence attachment by ID. Requires `confirm: true`. \
                       Set `purge: true` to delete it permanently instead of moving it to the \
                       trash (requires space admin): one not yet in the trash is moved there, \
                       then purged. An attachment already in the trash is refused without \
                       `purge: true`. Set `dry_run: true` (no `confirm` needed) to read the \
                       attachment and return what the delete would do (`outcome`) and the \
                       requests it would send, or the reason it would be refused, without \
                       deleting anything. Mirrors \
                       `jiraiya confluence attachment delete --force` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence attachment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_delete(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = delete_attachment_result(
            &api,
            &params.attachment_id,
            params.purge.unwrap_or(false),
            params.confirm,
            params.dry_run,
        )
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: restore a Confluence attachment from the trash.
    #[tool(
        description = "Restore a Confluence attachment from the space's trash (one deleted with \
                       `confluence_attachment_delete`). An attachment that is not in the trash \
                       is refused, and so is one whose filename another current attachment on \
                       its owning content has taken since (ignoring case). Returns the restored \
                       attachment as YAML (`id`, `title`, `media_type`, `file_size`, \
                       `download_url`, `version`, `page_id`, `file_id`). Set `dry_run: true` to \
                       make the checks and return the request that would be sent (method, path, \
                       body) without restoring anything. Mirrors `jiraiya confluence attachment \
                       restore --force` (and `--dry-run`).",
        annotations(
            title = "Restore Confluence attachment",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_attachment_restore(
        &self,
        Parameters(params): Parameters<ConfluenceAttachmentRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            attachment_restore_text(&ConfluenceApi::new(client), &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Diffs two versions of a Confluence page.
    #[tool(
        description = "Compare two versions of a Confluence page, or a blog post with \
                       `blog: true`. Returns a structurally-aware \
                       diff: walks the ADF tree, splits the document into heading-delimited \
                       sections, and reports per-block changes rather than character-level \
                       deltas over a serialization. A block's text includes what its status, \
                       date, emoji, mention and smart link nodes show, so changing one is a \
                       text change. Changes that leave the text alone (a \
                       link URL, bold, a panel type, a status colour, a task state, macro \
                       parameters, the order of blocks or list items) are reported as \
                       `formatting` deltas. The attributes Confluence adds for its own use \
                       (named `__...`, added to an older version's body) and the \
                       identifiers it assigns are not changes. \
                       \n\nVersion refs accept \"latest\", \"previous\", \"v-N\" (e.g. \
                       \"v-2\"), a numeric version, or an ISO 8601 date or timestamp (UTC \
                       unless it has an offset). `previous` is relative to `to`. \
                       \n\nDetail levels: `summary` (counts only), `outline` (default — \
                       per-section change kind + drill-in cursors), `full` (embeds per-section \
                       deltas, budget-truncated). \
                       \n\nMirrors `jiraiya confluence compare run`.",
        annotations(
            title = "Compare Confluence page versions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_compare(
        &self,
        Parameters(params): Parameters<ConfluenceCompareParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, instance_url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = fetch_compare_yaml(&api, &instance_url, &params)
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Drills into a single section diff using a cursor from a prior compare call.
    #[tool(
        description = "Drill into a section diff using a cursor returned by \
                       `confluence_compare` (outline mode). Stateless: the cursor encodes \
                       the page or blog post ID and version pair. Output formats: \"unified\" (default), \
                       \"side_by_side\", \"markdown_inline\". Mirrors \
                       `jiraiya confluence compare section`.",
        annotations(
            title = "Compare Confluence page section",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_compare_section(
        &self,
        Parameters(params): Parameters<ConfluenceCompareSectionParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let text = fetch_compare_section_text(&api, &params.cursor, params.format.as_deref())
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(text))
    }

    /// Tool: create a Confluence folder.
    #[tool(
        description = "Create a Confluence folder, which holds pages and other folders, in \
                       space `space_key`, e.g. `{space_key: \"ENG\", title: \"Release notes\"}`. \
                       Give `parent_id` (a page or folder ID) to nest it; without one, \
                       Confluence puts it under the space's home page. A blank title is \
                       refused, and so is a title another current folder of the space has, \
                       ignoring case (a page's title does not count). Returns the new folder \
                       as YAML (`id`, `title`, `space_key`, `parent_id`, `parent_type`, \
                       `url`). Put pages in it with `confluence_create`'s `parent_id` or \
                       `confluence_move`'s `target_id`. Set `dry_run: true` to make the \
                       create's checks (title, space, folder titles, parent) and return the \
                       request that would be sent (method, path, body) without creating the \
                       folder. \
                       Mirrors `jiraiya confluence folder create` (and its `--dry-run`).",
        annotations(
            title = "Create Confluence folder",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_folder_create(
        &self,
        Parameters(params): Parameters<ConfluenceFolderCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            folder_create_text(&ConfluenceApi::new(client), &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show a Confluence folder.
    #[tool(
        description = "Fetch a Confluence folder by ID (e.g. \"12345678\"; \
                       `confluence_children` lists folders with `type: folder`). Returns YAML: \
                       `id`, `title`, `status` (`current` or `trashed`), `space_key`, \
                       `space_id`, `parent_id` and `parent_type` (`page` or `folder`), \
                       `ancestors` (each `id` and `type`, from the top of the space down to \
                       the parent) and `url`. A trashed folder has no parent or ancestors. A \
                       page ID is not found here: use `confluence_read` for a page, and \
                       `confluence_children` for what a folder holds. \
                       Mirrors `jiraiya confluence folder get`.",
        annotations(
            title = "Get Confluence folder",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_folder_get(
        &self,
        Parameters(params): Parameters<ConfluenceFolderGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            to_yaml(&ConfluenceApi::new(client).get_folder(&params.id).await?)
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: move a Confluence folder to the trash. Requires `confirm: true`.
    #[tool(
        description = "Move a Confluence folder to the space's trash. Only the folder is \
                       deleted: Confluence moves its pages and folders up to the folder's \
                       parent, and the reply names where they went. A folder already in the \
                       trash is refused, as is one in any other status but `current`: this \
                       tool never purges. Requires `confirm: true`. Set `dry_run: true` (no \
                       `confirm` needed) to read the folder and return what the delete would \
                       do (`outcome`) and the request it would send, or the reason it would \
                       be refused, without deleting anything. Use `confluence_delete` for a \
                       page. Mirrors `jiraiya confluence folder delete --force` (and \
                       `--dry-run`).",
        annotations(
            title = "Delete Confluence folder",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_folder_delete(
        &self,
        Parameters(params): Parameters<ConfluenceFolderDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = run_confluence_folder_delete(&params)
            .await
            .map_err(tool_error)?;
        Ok(write_result(params.dry_run, text))
    }

    /// Tool: restore a Confluence folder from the trash.
    #[tool(
        description = "Restore a Confluence folder from the space's trash (one deleted with \
                       `confluence_folder_delete`). Confluence puts it back under the space's \
                       home page, not under its former parent, and empty: the pages and \
                       folders that moved up when it was deleted stay where they are (move \
                       them back with `confluence_move`). A folder that is not in the trash \
                       is refused, and so is one whose title another current folder of the \
                       space has taken since: Confluence would restore it regardless, leaving \
                       two folders with one title. That check searches with CQL, which misses \
                       a folder created or restored in the last half-minute or so. The \
                       folders directly under the home page are therefore listed as well, \
                       which shows a new one there at once; one deeper in the space can \
                       still be missed. Returns \
                       the restored folder as YAML (`id`, \
                       `title`, `status`, `parent_id`, `parent_type`, `url`). Set `dry_run: \
                       true` to make the checks and return the request that would be sent \
                       (method, path, body) without restoring anything. Use \
                       `confluence_restore` for a page. Mirrors `jiraiya confluence folder \
                       restore --force` (and `--dry-run`).",
        annotations(
            title = "Restore Confluence folder",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_folder_restore(
        &self,
        Parameters(params): Parameters<ConfluenceFolderRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _url) = create_client()?;
            folder_restore_text(&ConfluenceApi::new(client), &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

// ── Internal run_* helpers ──────────────────────────────────────────

/// Creates the folder `params` describe, or with `dry_run` returns the
/// request after the create's checks.
async fn folder_create_text(
    api: &ConfluenceApi,
    params: &ConfluenceFolderCreateParams,
) -> Result<String> {
    let new = api
        .check_new_folder(
            &params.space_key,
            &params.title,
            params.parent_id.as_deref(),
        )
        .await?;
    if params.dry_run {
        return dry_run_request_yaml("POST", NewFolder::PATH.to_string(), Some(new.body()));
    }
    to_yaml(&api.create_folder(&new).await?)
}

/// Runs `confluence_folder_delete`: refuses without `confirm` (unless a dry
/// run) before building the client.
async fn run_confluence_folder_delete(params: &ConfluenceFolderDeleteParams) -> Result<String> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_folder_delete moves folder {} to the trash — pass `confirm: true` to \
             proceed.",
            params.id
        );
    }
    let (client, _url) = create_client()?;
    folder_delete_text(&ConfluenceApi::new(client), params).await
}

/// Moves folder `params.id` to the trash, or with `dry_run` says what that
/// would do.
async fn folder_delete_text(
    api: &ConfluenceApi,
    params: &ConfluenceFolderDeleteParams,
) -> Result<String> {
    let id = &params.id;
    if params.dry_run {
        let folder = api
            .plan_folder_delete(id)
            .await
            .with_context(|| format!("Deleting folder {id} would be refused"))?;
        return dry_run_deletes_yaml(
            format!(
                "Folder {id} ({}) would be moved to the trash. Its pages and folders would move \
                 up to {}, not be deleted.",
                folder.title,
                folder.children_destination()
            ),
            vec![format!(
                "{}/{}",
                NewFolder::PATH,
                path_segment("folder ID", id)?
            )],
        );
    }
    let folder = api.delete_folder(id).await?;
    Ok(format!(
        "Moved folder {id} ({}) to the trash. Its pages and folders moved up to {}.",
        folder.title,
        folder.children_destination()
    ))
}

/// Restores folder `params.id` from the trash, or with `dry_run` returns
/// the request after the restore's checks.
async fn folder_restore_text(
    api: &ConfluenceApi,
    params: &ConfluenceFolderRestoreParams,
) -> Result<String> {
    let id = &params.id;
    if params.dry_run {
        let restore = api
            .plan_folder_restore(id)
            .await
            .with_context(|| format!("Restoring folder {id} would be refused"))?;
        return dry_run_request_yaml("PUT", restore.path(), Some(restore.body()));
    }
    to_yaml(&api.restore_folder(id).await?)
}

/// Restores attachment `params.attachment_id` from the trash, or with
/// `dry_run` returns the request after the restore's checks.
async fn attachment_restore_text(
    api: &ConfluenceApi,
    params: &ConfluenceAttachmentRestoreParams,
) -> Result<String> {
    let id = &params.attachment_id;
    if params.dry_run {
        let restore = api
            .plan_attachment_restore(id)
            .await
            .with_context(|| format!("Restoring attachment {id} would be refused"))?;
        return dry_run_request_yaml("PUT", restore.path(), Some(restore.body()));
    }
    to_yaml(&api.restore_attachment(id).await?)
}

async fn run_confluence_read(
    id: &str,
    read_as: impl Into<ReadAs>,
    output_file: Option<&OutputFile>,
    version: Option<u32>,
) -> Result<String> {
    read_content(
        ConfluenceContentType::Page,
        id,
        read_as,
        output_file,
        version,
    )
    .await
}

/// Reads a page or blog post, at historical `version` if one is given, as its
/// source in a format or as Confluence renders it.
pub(super) async fn read_content(
    content_type: ConfluenceContentType,
    id: &str,
    read_as: impl Into<ReadAs>,
    output_file: Option<&OutputFile>,
    version: Option<u32>,
) -> Result<String> {
    read_content_noted(content_type, id, read_as, output_file, version)
        .await
        .map(|(text, _)| text)
}

/// [`read_content`], with what is said apart from an inline answer: the
/// version of a body in storage format on Server and Data Center. A summary of
/// `output_file` names it itself.
pub(super) async fn read_content_noted(
    content_type: ConfluenceContentType,
    id: &str,
    read_as: impl Into<ReadAs>,
    output_file: Option<&OutputFile>,
    version: Option<u32>,
) -> Result<(String, Option<String>)> {
    let (client, instance_url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let hint = if output_file.is_some() {
        READ_TO_FILE_MCP
    } else {
        READ_MCP
    };
    let source = || async {
        let item = match version {
            Some(v) => api.get_content_at_version(content_type, id, v).await,
            None => api.content(content_type).get_content(id).await,
        };
        api.hint_content_type(item, content_type, id, hint).await
    };
    let mut note = None;
    let (text, label) = match read_as.into() {
        ReadAs::Source(format) => {
            let item = source().await?;
            let label = format_label(&format);
            (render_content_item(&item, format, &instance_url)?, label)
        }
        ReadAs::Section(selector) => (
            section_document(&source().await?, &instance_url, &selector)?,
            format_label(&ContentFormat::Jfm),
        ),
        ReadAs::Rendered { jira } => {
            let content = api.get_rendered_content(content_type, id, version).await;
            let mut content = api
                .hint_content_type(content, content_type, id, hint)
                .await?;
            api.fill_rendered_macros(&mut content, jira).await;
            (content.to_document(&instance_url)?, "rendered")
        }
        ReadAs::Storage if api.is_server_dc() => {
            let (body, held) = confluence_storage::read(&api, content_type, id, version).await?;
            note = Some(held);
            (body, "storage")
        }
        ReadAs::Storage => {
            let storage = api.get_storage_content(content_type, id, version).await;
            let storage = api
                .hint_content_type(storage, content_type, id, hint)
                .await?;
            (storage, "storage")
        }
    };
    match output_file {
        Some(output) => {
            let mut summary = output.write_yaml(&text, label)?;
            if let Some(note) = note {
                summary.push_str(&note.replacen(" (", "  # (", 1));
                summary.push('\n');
            }
            Ok((summary, None))
        }
        None => Ok((text, note)),
    }
}

/// String label for a [`ContentFormat`], used in write summaries.
fn format_label(format: &ContentFormat) -> &'static str {
    match format {
        ContentFormat::Jfm => "jfm",
        ContentFormat::Adf => "adf",
    }
}

async fn run_confluence_search(cql: &str, limit: u32, excerpt: SearchExcerpt) -> Result<String> {
    let (client, _instance_url) = create_client()?;
    let result = client.search_confluence(cql, limit, excerpt).await?;
    serialize_search_results(&result)
}

/// Creates a Confluence page and returns the new page ID.
#[cfg(test)]
pub(super) async fn run_confluence_create(params: &ConfluenceCreateParams) -> Result<String> {
    create_content(ConfluenceContentType::Page, params).await
}

/// Creates a Confluence page or blog post and returns its ID.
///
/// Two modes: from a full JFM `document` (frontmatter resolved like the CLI),
/// or from explicit `space_key`/`title`/`content` fields. When the document
/// path shadows a frontmatter value with an explicit parameter, a `warning:`
/// line is prepended to the returned ID, or listed under the `warnings` of a
/// dry run's YAML (and logged). Validation runs before any client
/// construction so input errors short-circuit before the wire.
pub(super) async fn create_content(
    content_type: ConfluenceContentType,
    params: &ConfluenceCreateParams,
) -> Result<String> {
    create_content_with(content_type, params, NewContentOptions::default()).await
}

/// [`create_content`] for content created with `options`. With `root_level`,
/// a `parent_id` parameter is refused, and a document's is not applied, with a
/// warning.
pub(super) async fn create_content_with(
    content_type: ConfluenceContentType,
    params: &ConfluenceCreateParams,
    options: NewContentOptions,
) -> Result<String> {
    if confluence_storage::is_storage(params.format.as_deref()) {
        if params.document.is_none() && params.document_path.is_none() {
            return create_storage_tool(content_type, params, options).await;
        }
        // Cloud ignores `format` with a document.
        if ConfluenceApi::new(create_client()?.0).is_server_dc() {
            anyhow::bail!(
                "`document` is a JFM document: with `format: \"storage\"`, give the body alone \
                 as `content`, with `space_key` and `title`. Nothing was sent"
            );
        }
    }
    // A document's status is checked once its frontmatter is read.
    options.check(
        content_type,
        params.parent_id.as_deref(),
        PageStatus::Current,
    )?;
    // Resolve the inline-or-path pairs before any mode branching so a bad path
    // fails fast and the `document` vs `content` exclusivity check sees the
    // effective values.
    let document = resolve_content_input(
        params.document.as_deref(),
        params.document_path.as_deref(),
        "document",
    )?;
    let content = resolve_content_input(
        params.content.as_deref(),
        params.content_path.as_deref(),
        "content",
    )?;

    if let Some(document) = document.as_deref() {
        if content.is_some() {
            anyhow::bail!(
                "Provide either `document` or `content`, not both — the document body becomes \
                 the page body"
            );
        }

        let mut resolved = resolve_confluence_create(
            content_type,
            document,
            params.space_key.as_deref(),
            params.title.as_deref(),
            params.parent_id.as_deref(),
        )?;
        let root_warning = options
            .root_level
            .then(|| resolved.drop_parent_for_root_level())
            .flatten();
        for shadowed in &resolved.shadowed {
            tracing::warn!("{}", shadowed.message());
        }
        check_page_title(&resolved.title)?;
        options.check(content_type, resolved.parent_id.as_deref(), resolved.status)?;
        let media_warnings = check_unknown_media(
            &resolved.adf,
            BodyWrite::Create,
            content_type,
            &resolved.title,
            on_unknown_media(params.unlink_media),
        )?;

        if params.dry_run {
            return confluence_create_dry_run(
                content_type,
                &resolved.space_key,
                &resolved.title,
                resolved.parent_id.as_deref(),
                resolved.status,
                options,
                &resolved.adf,
                &resolved.site,
                resolved
                    .shadowed
                    .iter()
                    .map(ShadowedField::message)
                    .chain(root_warning)
                    .chain(media_warnings)
                    .collect(),
            )
            .await;
        }
        root_warning
            .into_iter()
            .chain(media_warnings)
            .for_each(warnings::report);

        let (client, instance_url) = create_client()?;
        resolved.site.check(&instance_url)?;
        let api = ConfluenceApi::new(client);
        let id = api
            .create_content_with(
                content_type,
                &resolved.space_key,
                &resolved.title,
                &resolved.adf,
                resolved.parent_id.as_deref(),
                resolved.status,
                options,
            )
            .await?;
        return Ok(prepend_warnings(&resolved.shadowed, id));
    }

    // Frontmatter in `content` is refused first: it may be what was meant to
    // carry the space and title.
    let format = parse_format(params.format.as_deref())?;
    if let (ContentFormat::Jfm, Some(content)) = (&format, content.as_deref()) {
        refuse_frontmatter_in_content(content)?;
    }
    let space_key = params.space_key.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "`space_key` is required (or provide a `document` whose frontmatter carries \
             `space_key:`)"
        )
    })?;
    let title = params.title.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "`title` is required (or provide a `document` whose frontmatter carries `title:`)"
        )
    })?;
    let content = content
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("`content` is required (or provide a `document`)"))?;
    check_page_title(title)?;

    let adf = match format {
        ContentFormat::Jfm => body_to_validated_adf(content)?,
        ContentFormat::Adf => ValidatedAdfDocument::try_new(AdfDocument::from_json_str(content)?)?,
    };
    check_body(&adf, LinkWrite::Create)?;
    let media_warnings = check_unknown_media(
        &adf,
        BodyWrite::Create,
        content_type,
        title,
        on_unknown_media(params.unlink_media),
    )?;

    if params.dry_run {
        return confluence_create_dry_run(
            content_type,
            space_key,
            title,
            params.parent_id.as_deref(),
            PageStatus::Current,
            options,
            &adf,
            &DocumentSite::default(),
            media_warnings,
        )
        .await;
    }
    media_warnings.into_iter().for_each(warnings::report);

    let (client, _instance_url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let id = api
        .create_content_with(
            content_type,
            space_key,
            title,
            &adf,
            params.parent_id.as_deref(),
            PageStatus::Current,
            options,
        )
        .await?;
    Ok(id)
}

/// Refuses a `content` body that opens with JFM frontmatter, which `content`
/// does not read: its `parent_id`, `space_key` and `title` would be dropped
/// without a word (issue #277). A `document` is resolved from its frontmatter.
fn refuse_frontmatter_in_content(content: &str) -> Result<()> {
    // Not to be sent as `document` either.
    refuse_view(content)?;
    if declares_jfm_frontmatter(content) {
        anyhow::bail!(
            "`content` opens with a JFM frontmatter block, which `content` does not read: pass \
             a `type: confluence` document as `document` (or `document_path`) to create from \
             its frontmatter, or remove the block to create from the body alone"
        );
    }
    Ok(())
}

/// A create dry run: makes the checks the create makes (the document's site,
/// the space, the title and the parent), and returns the request that would
/// be sent, with `warnings` and those of its own under a first `warnings`
/// key. Without credentials the preview still checks the input, with a
/// warning.
#[allow(clippy::too_many_arguments)]
async fn confluence_create_dry_run(
    content_type: ConfluenceContentType,
    space_key: &str,
    title: &str,
    parent_id: Option<&str>,
    status: PageStatus,
    options: NewContentOptions,
    adf: &ValidatedAdfDocument,
    site: &DocumentSite,
    mut warnings: Vec<String>,
) -> Result<String> {
    let space_id = match create_client() {
        Ok((client, instance_url)) => {
            site.check(&instance_url)?;
            let check = ConfluenceApi::new(client)
                .check_new_content(content_type, space_key, title, parent_id, status)
                .await?;
            warnings.extend(check.unchecked);
            Some(check.space_id)
        }
        Err(err) => {
            let err = offline_reason(err)?;
            warnings.push(format!(
                "the site was not read ({err:#}); only the input was checked"
            ));
            None
        }
    };
    let space = match &space_id {
        Some(id) => ("spaceId", id.as_str()),
        None => ("spaceKey", space_key),
    };
    let preview = confluence_create_dry_run_preview(
        content_type,
        space,
        title,
        parent_id,
        status,
        options,
        adf,
    )?;
    Ok(prepend_warnings_key(&warnings, preview))
}

/// Builds the would-be `POST /wiki/api/v2/pages` (or `blogposts`) request for a
/// create dry-run. `space` is the body's space property: the `spaceId` sent on
/// the wire, or the `spaceKey` when the ID could not be looked up.
pub(super) fn confluence_create_dry_run_preview(
    content_type: ConfluenceContentType,
    space: (&str, &str),
    title: &str,
    parent_id: Option<&str>,
    status: PageStatus,
    options: NewContentOptions,
    adf: &ValidatedAdfDocument,
) -> Result<String> {
    let mut body = serde_json::Map::new();
    body.insert(
        space.0.to_string(),
        serde_json::Value::String(space.1.to_string()),
    );
    body.insert(
        "title".to_string(),
        serde_json::Value::String(title.to_string()),
    );
    if let Some(parent_id) = parent_id {
        body.insert(
            "parentId".to_string(),
            serde_json::Value::String(parent_id.to_string()),
        );
    }
    body.insert(
        "status".to_string(),
        serde_json::Value::String(status.as_str().to_string()),
    );
    if let Some(subtype) = options.subtype() {
        body.insert(
            "subtype".to_string(),
            serde_json::Value::String(subtype.to_string()),
        );
    }
    body.insert(
        "body".to_string(),
        serde_json::json!({
            "representation": "atlas_doc_format",
            "value": serde_json::to_value(adf).context("Failed to serialize ADF document")?,
        }),
    );
    dry_run_request_yaml(
        "POST",
        format!(
            "/wiki/api/v2/{}{}",
            content_type.collection(),
            options.query()
        ),
        Some(serde_json::Value::Object(body)),
    )
}

/// What a tool does with media that what it sends would lose, as its
/// `unlink_media` says (see [`check_unknown_media`]).
pub(super) fn on_unknown_media(unlink: bool) -> OnUnknownMedia {
    if unlink {
        OnUnknownMedia::Unlink
    } else {
        OnUnknownMedia::Refuse(Some("set `unlink_media: true`"))
    }
}

/// What a tool does with an editor draft that differs from the content it
/// changes, as its `overwrite_editor_draft` says.
pub(super) fn on_editor_draft(overwrite: bool) -> OnEditorDraft {
    if overwrite {
        OnEditorDraft::Overwrite
    } else {
        OnEditorDraft::Refuse(Some("set `overwrite_editor_draft: true`"))
    }
}

/// The switches of a `confluence_write` or `confluence_blog_write` call.
#[derive(Debug, Clone)]
pub(super) struct WriteOptions {
    pub(super) allow_mismatch: bool,
    pub(super) ignore_version: bool,
    pub(super) detach_comments: bool,
    pub(super) unlink_media: bool,
    pub(super) allow_unchanged: bool,
    pub(super) overwrite_editor_draft: bool,
    pub(super) version_message: Option<String>,
    pub(super) dry_run: bool,
}

/// [`write_content`], embedding the images of JFM `content` first
/// ([`embed_page_images`]): the `attachment:` references and, with
/// `upload_images`, the local paths. Nothing is uploaded for a write that
/// would be refused.
pub(super) async fn write_content_with_images(
    content_type: ConfluenceContentType,
    id: &str,
    content: String,
    content_path: Option<&str>,
    upload_images: bool,
    format: ContentFormat,
    options: WriteOptions,
) -> Result<String> {
    let content =
        if matches!(format, ContentFormat::Jfm) && has_embeddable_images(&content, upload_images) {
            let (client, _url) = create_client()?;
            // The dry run of the write makes every check of it.
            let preflight = WriteOptions {
                dry_run: true,
                ..options.clone()
            };
            let preflight_format = format.clone();
            let caller_dry_run = options.dry_run;
            let api = ConfluenceApi::new(client);
            embed_page_images(
                ConfluenceAttachmentStore::new(&api, id).of_type(content_type),
                content,
                content_path,
                upload_images,
                options.dry_run,
                |preview| async move {
                    write_content_for(
                        content_type,
                        id,
                        &preview,
                        preflight_format,
                        preflight,
                        caller_dry_run,
                    )
                    .await
                    .map(drop)
                },
            )
            .await?
        } else {
            content
        };
    write_content(content_type, id, &content, format, options).await
}

/// Refuses `expected_version` where nothing would check it.
pub(super) fn refuse_expected_version(expected_version: Option<u32>) -> Result<()> {
    if expected_version.is_some() {
        anyhow::bail!(
            "`expected_version` is only for `format: \"storage\"`: a JFM document carries its \
             version in its frontmatter"
        );
    }
    Ok(())
}

/// `confluence_write` and `confluence_blog_write` with `format: "storage"`.
pub(super) async fn write_storage_tool(
    content_type: ConfluenceContentType,
    params: &ConfluenceWriteParams,
) -> Result<String> {
    confluence_storage::refuse_converted_params(&[
        (params.allow_mismatch, "allow_mismatch"),
        (params.detach_comments, "detach_comments"),
        (params.unlink_media, "unlink_media"),
        (params.overwrite_editor_draft, "overwrite_editor_draft"),
        (params.upload_images, "upload_images"),
    ])?;
    let body = require_content_input(
        params.content.as_deref(),
        params.content_path.as_deref(),
        "content",
    )?;
    check_raw_body(&body, RawFormat::Storage)?;
    let (client, _url) = create_client()?;
    confluence_storage::write(
        &ConfluenceApi::new(client),
        &confluence_storage::Write {
            content_type,
            id: &params.id,
            body: &body,
            expected_version: params.expected_version,
            ignore_version: params.ignore_version,
            message: params.version_message.as_deref(),
            allow_unchanged: params.allow_unchanged,
            dry_run: params.dry_run,
        },
    )
    .await
}

/// A create with `format: "storage"`, whose body is `content` as it is.
async fn create_storage_tool(
    content_type: ConfluenceContentType,
    params: &ConfluenceCreateParams,
    options: NewContentOptions,
) -> Result<String> {
    confluence_storage::refuse_converted_params(&[
        (options.private, "private"),
        (options.root_level, "root_level"),
        (options.live_doc, "live"),
        (params.unlink_media, "unlink_media"),
    ])?;
    let body = resolve_content_input(
        params.content.as_deref(),
        params.content_path.as_deref(),
        "content",
    )?
    .context("`content` or `content_path` is required with `format: \"storage\"`")?;
    let new = NewStorageContent {
        content_type,
        space: params
            .space_key
            .as_deref()
            .context("`space_key` is required with `format: \"storage\"`")?,
        title: params
            .title
            .as_deref()
            .context("`title` is required with `format: \"storage\"`")?,
        parent_id: params.parent_id.as_deref(),
        body: &body,
    };
    new.request()?;
    let (client, _url) = create_client()?;
    confluence_storage::create(&ConfluenceApi::new(client), &new, params.dry_run).await
}

/// Writes `content` to the page or blog post `id`.
async fn write_content(
    content_type: ConfluenceContentType,
    id: &str,
    content: &str,
    format: ContentFormat,
    options: WriteOptions,
) -> Result<String> {
    let caller_dry_run = options.dry_run;
    write_content_for(content_type, id, content, format, options, caller_dry_run).await
}

/// [`write_content`] for a caller whose own call is a dry run or not, as
/// `caller_dry_run` says: the preflight of an image upload is a dry run of a
/// write that may not be one, and only a dry run's error opens with a verdict.
async fn write_content_for(
    content_type: ConfluenceContentType,
    id: &str,
    content: &str,
    format: ContentFormat,
    options: WriteOptions,
    caller_dry_run: bool,
) -> Result<String> {
    let WriteOptions {
        allow_mismatch,
        ignore_version,
        detach_comments,
        unlink_media,
        allow_unchanged,
        overwrite_editor_draft,
        version_message,
        dry_run,
    } = options;
    check_version_message(version_message.as_deref())?;
    let content = parse_page_content(content, format)?;
    // Its `attachment:` references are checked once the page is read, against
    // those the page holds.
    let refs = AttachmentRefs::of_doc(&content.adf);
    let adf =
        ValidatedAdfDocument::try_new_over(content.adf.clone(), content.source.as_deref(), &refs)
            .map_err(|err| {
            let err = anyhow::Error::from(err);
            if caller_dry_run {
                err.context(INVALID_VERDICT)
            } else {
                err
            }
        })?;
    let on_mismatch = if allow_mismatch {
        OnMismatch::Allow
    } else {
        OnMismatch::Refuse(Some("set `allow_mismatch: true`"))
    };
    let on_stale = if ignore_version {
        OnStaleVersion::Overwrite
    } else {
        OnStaleVersion::Refuse(Some("set `ignore_version: true`"))
    };
    let on_detach = if detach_comments {
        OnDetach::Allow
    } else {
        OnDetach::Refuse(Some("set `detach_comments: true`"))
    };
    // Refuse what can be refused without reading the content.
    if let Err(refusal) = check_target(&content, id, content_type, None, on_mismatch) {
        // A document for another kind of content may be written to an ID that
        // is not the tool's: say so rather than how to write it.
        if describes_other_target(&content, id, content_type) {
            if let Ok((client, _)) = create_client() {
                let api = ConfluenceApi::new(client);
                return Err(name_refused_target(
                    refusal,
                    &content,
                    &api,
                    content_type,
                    id,
                    WRITE_MCP,
                )
                .await);
            }
        }
        return Err(refusal);
    }
    let on_unknown = on_unknown_media(unlink_media);

    let (client, instance_url) = match create_client() {
        Ok(client) => client,
        // A dry run stays usable as an offline check of the input; it just
        // cannot say how the page would change.
        Err(err) if dry_run => {
            let err = offline_reason(err)?;
            refs.check(&AttachmentRefs::default())?;
            let media_warnings = check_unknown_media(
                &content.adf,
                BodyWrite::Document,
                content_type,
                id,
                on_unknown,
            )?;
            let preview = confluence_write_dry_run_preview(
                UNKNOWN_VERDICT.to_string(),
                content_type,
                id,
                content.title(),
                content.status().unwrap_or_default(),
                None,
                version_message.as_deref(),
                &adf,
                None,
            )?;
            let mut warnings = vec![format!(
                "the {content_type} was not read ({err:#}); only the input was checked"
            )];
            warnings.extend(body_warnings(&content.adf, LinkWrite::Update));
            warnings.extend(media_warnings);
            return Ok(prepend_warnings_key(&warnings, preview));
        }
        Err(err) => return Err(err),
    };
    let confluence = ConfluenceApi::new(client);
    let api = confluence
        .content(content_type)
        .with_version_message(version_message);
    let current = confluence
        .hint_content_type(api.get_content(id).await, content_type, id, WRITE_MCP)
        .await?;
    // A comment added since the document was read keeps its highlight.
    let (content, kept) = content.keeping_added_highlights(&current, &instance_url);
    let adf = match content {
        Cow::Owned(ref content) => ValidatedAdfDocument::try_new_over(
            content.adf.clone(),
            content.source.as_deref(),
            &refs,
        )?,
        Cow::Borrowed(_) => adf,
    };
    let mut plan = plan_page_write(&content, id, &current, &instance_url, on_mismatch, on_stale)?;
    refs.check(&AttachmentRefs::of_stored(current.body_adf.as_ref()))?;
    let (media_warnings, rebuilt) = resolve_write_media(
        &api,
        &current,
        &adf,
        BodyWrite::Document,
        content_type,
        id,
        on_unknown,
    )
    .await?;
    if let Some(warning) = draft_message_warning(api.version_message(), &current) {
        plan.push_warning(warning);
    }
    if plan.unchanged && !allow_unchanged && !plan.message_asks_for_a_version(api.version_message())
    {
        let mut report = unchanged_message(content_type, id, "set `allow_unchanged: true`");
        let unrecorded = unrecorded_message_note(api.version_message());
        if !unrecorded.is_empty() {
            report.push('.');
            report.push_str(unrecorded);
        }
        if dry_run {
            let preview = dry_run_skipped_yaml(NO_CHANGES_VERDICT, report)?;
            return Ok(prepend_warnings_key(&plan.skipped_warnings, preview));
        }
        return Ok(warning_lines(&plan.skipped_warnings) + &report);
    }
    // Only now is there a write to make: a skipped one unlinks nothing
    // (rust-works/jiraiya#808).
    plan.warnings.extend(kept.note());
    plan.warnings.extend(media_warnings);
    if dry_run {
        // The write checks the new title against the space as it sends it.
        api.check_title_change(id, &current, plan.title.as_deref())
            .await?;
    }
    plan.warnings.extend(
        check_write_anchors_after(&api, id, &current, &adf, on_detach, &kept.unkept).await?,
    );
    plan.warnings.extend(
        check_write_draft(&api, id, &current, on_editor_draft(overwrite_editor_draft)).await?,
    );

    if dry_run {
        let preview = confluence_write_dry_run_preview(
            would_update_verdict(plan.base_version, plan.next_version(), plan.unchanged),
            content_type,
            id,
            Some(plan.resulting_title()),
            plan.status,
            plan.next_version(),
            api.version_message(),
            &adf,
            rebuilt.as_ref(),
        )?;
        return Ok(prepend_warnings_key(&plan.warnings, preview));
    }

    let mut report = warning_lines(&plan.warnings);

    let outcome = match &rebuilt {
        Some(rebuilt) => {
            api.update_rebuilt_content(id, &adf, rebuilt, plan.title.as_deref(), plan.base_version)
                .await?
        }
        None => {
            api.update_content(id, &adf, plan.title.as_deref(), plan.base_version)
                .await?
        }
    };
    if let Some(version) = outcome.kept() {
        report.push_str(&no_new_version_message(content_type.noun(), id, version));
        let unrecorded = unrecorded_message_note(api.version_message());
        if !unrecorded.is_empty() {
            report.push('.');
            report.push_str(unrecorded);
        }
        return Ok(report);
    }
    report.push_str(&format!("Updated {id}"));
    if let UpdateOutcome::NewVersion(version) = outcome {
        report.push_str(&format!(" (version {version})"));
    }
    if plan.title.is_some() {
        report.push_str(&format!("\nTitle: {}", plan.describe_title()));
    }
    Ok(report)
}

/// Builds the would-be `PUT /wiki/api/v2/pages/{id}` (or `blogposts/{id}`)
/// request for a write dry-run, under the `outcome` verdict the CLI's dry run
/// opens with, mirroring the `ConfluenceUpdateRequest` wire
/// body. When the page was not read, the version number is omitted and the
/// title may be unknown. On the wire the ADF is embedded as a JSON string under
/// `body.value`; it is shown here as a nested value for readability.
#[allow(clippy::too_many_arguments)]
fn confluence_write_dry_run_preview(
    outcome: String,
    content_type: ConfluenceContentType,
    id: &str,
    title: Option<&str>,
    status: PageStatus,
    version: Option<u32>,
    message: Option<&str>,
    adf: &ValidatedAdfDocument,
    rebuilt: Option<&RebuiltMedia>,
) -> Result<String> {
    let adf_value = serde_json::to_value(adf).context("Failed to serialize ADF document")?;
    let body_payload = match rebuilt {
        Some(rebuilt) => serde_json::json!({
            "representation": "storage",
            "adf": adf_value,
            "rebuilt_attachments": rebuilt.attachments(),
        }),
        None => serde_json::json!({
            "representation": "atlas_doc_format",
            "value": adf_value,
        }),
    };
    let mut body = serde_json::json!({
        "id": id,
        "status": status.as_str(),
        "title": title.unwrap_or("<current title kept at send time>"),
        "body": body_payload,
    });
    if let Some(version) = version {
        body["version"]["number"] = serde_json::json!(version);
    }
    if let Some(message) = message {
        body["version"]["message"] = serde_json::json!(message);
    }
    let what = match content_type {
        ConfluenceContentType::Page => "page ID",
        ConfluenceContentType::BlogPost => "blog post ID",
    };
    dry_run_outcome_yaml(
        outcome,
        "PUT",
        format!(
            "/wiki/api/v2/{}/{}",
            content_type.collection(),
            path_segment(what, id)?
        ),
        Some(body),
    )
}

async fn run_confluence_delete(params: &ConfluenceDeleteParams) -> Result<String> {
    let purge = params.purge.unwrap_or(false);
    let draft = params.draft.unwrap_or(false);
    if params.recursive {
        return run_confluence_subtree_delete(params, purge, draft).await;
    }
    if params.expected_count.is_some() {
        anyhow::bail!("`expected_count` is only used with `recursive: true`");
    }
    delete_or_discard(
        ConfluenceContentType::Page,
        &params.id,
        DeleteOptions {
            confirm: params.confirm,
            purge,
            draft,
            dry_run: params.dry_run,
        },
    )
    .await
}

/// Checks pre-credential guards, then plans and (unless `dry_run`) executes a
/// recursive Confluence subtree delete.
async fn run_confluence_subtree_delete(
    params: &ConfluenceDeleteParams,
    purge: bool,
    draft: bool,
) -> Result<String> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_delete with `recursive: true` moves a page and everything under it to \
             the trash — pass `confirm: true` (and `expected_count` from `dry_run: true`) to \
             proceed, or `dry_run: true` to preview the subtree."
        );
    }
    if purge || draft {
        anyhow::bail!(
            "`recursive` moves a subtree to the trash and cannot be combined with `purge` or \
             `draft`"
        );
    }
    if !params.dry_run && params.expected_count.is_none() {
        anyhow::bail!(
            "Refusing to delete a subtree without `expected_count`: call `confluence_delete` \
             with `recursive: true` and `dry_run: true` first, then pass the `count` it returns \
             so pages added beneath it cannot be trashed unseen."
        );
    }
    let (client, _instance_url) = create_client()?;
    subtree_delete_yaml(
        &ConfluenceApi::new(client),
        &params.id,
        params.expected_count,
        params.dry_run,
    )
    .await
}

/// Plans (and, unless `dry_run`, applies) a recursive subtree delete via `api`
/// and renders the YAML preview or report.
async fn subtree_delete_yaml(
    api: &ConfluenceApi,
    id: &str,
    expected_count: Option<usize>,
    dry_run: bool,
) -> Result<String> {
    let task = TaskCall::current();
    let plan = task
        .read_before_submitting(Box::pin(api.plan_subtree_delete(id, SUBTREE_MCP)))
        .await
        .map_err(|err| {
            if dry_run && err.downcast_ref::<Cancelled>().is_none() {
                err.context(format!(
                    "Deleting the subtree of page {id} would be refused"
                ))
            } else {
                err
            }
        })?;
    if dry_run {
        if let Some(expected) = expected_count {
            plan.expect_count(expected, SUBTREE_MCP)?;
        }
        return subtree_dry_run_yaml(&plan);
    }
    task.check_not_cancelled()?;
    let mut report = Box::pin(api.apply_subtree_delete(&plan, expected_count, SUBTREE_MCP)).await?;
    task.record(subtree_progress(&report));
    for result in &mut report.results {
        if let Some(detail) = &mut result.detail {
            shorten_reason(detail);
        }
    }
    serde_norway::to_string(&report)
        .context("Failed to serialize the subtree delete report as YAML")
}

/// Renders a recursive subtree delete's dry-run preview as YAML.
fn subtree_dry_run_yaml(plan: &SubtreeDeletePlan) -> Result<String> {
    #[derive(Serialize)]
    struct SubtreeDryRun {
        dry_run: bool,
        outcome: String,
        count: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        former_parent: Option<ContentParent>,
        items: Vec<SubtreeItem>,
        requests: Vec<DryRunDeleteRequest>,
    }
    #[derive(Serialize)]
    struct DryRunDeleteRequest {
        method: &'static str,
        path: String,
    }
    let how = if plan.count() > 1 {
        ", leaves first"
    } else {
        " (nothing is under it)"
    };
    let note = plan
        .restore_note(false)
        .map(|note| format!(" {note}"))
        .unwrap_or_default();
    let outcome = format!(
        "{} would be moved to the trash{how}.{note}",
        capitalised(&plan.target_phrase())
    );
    let requests = plan
        .removal_paths()?
        .into_iter()
        .map(|path| DryRunDeleteRequest {
            method: "DELETE",
            path,
        })
        .collect();
    serde_norway::to_string(&SubtreeDryRun {
        dry_run: true,
        outcome,
        count: plan.count(),
        former_parent: plan.parent.clone(),
        items: plan.delete_order(),
        requests,
    })
    .context("Failed to serialize dry-run preview as YAML")
}

/// Request-log note recorded for a recursive subtree delete.
fn subtree_progress(report: &SubtreeDeleteReport) -> String {
    let ids = &report.ids;
    let listed = |ids: &[String]| {
        if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        }
    };
    format!(
        "Subtree delete of page {} ({} items). Trashed: {}. Failed: {}. Not tried: {}",
        report.root_id,
        report.count,
        listed(&ids.trashed),
        listed(&ids.failed),
        listed(&ids.not_tried)
    )
}

/// The flags of a `confluence_delete` or `confluence_blog_delete` call.
#[derive(Debug, Clone, Copy)]
pub(super) struct DeleteOptions {
    /// The caller passed `confirm: true`.
    pub confirm: bool,
    /// Delete permanently rather than move to the trash.
    pub purge: bool,
    /// Discard a draft that has never been published.
    pub draft: bool,
    /// Report what would be done instead of doing it.
    pub dry_run: bool,
}

/// Renders `removal` of `content_type` `id`, from under `parent`, as a
/// dry-run preview in YAML.
fn delete_dry_run_yaml(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    removal: ContentRemoval,
    parent: Option<&ContentParent>,
) -> Result<String> {
    let children = api
        .children_move(content_type, removal, parent)
        .map(|children| format!(" {}", children.in_a_dry_run()))
        .unwrap_or_default();
    dry_run_deletes_yaml(
        format!(
            "{} {id} would be {}.{children}",
            content_type.capitalized(),
            removal.outcome()
        ),
        api.removal_paths(content_type, id, removal)?,
    )
}

/// Deletes a page or blog post, or with `draft` discards a draft one, once
/// `confirm` is set, and says what was done. A dry run needs no `confirm`: it
/// reads the item and says what would be done, or fails as the delete would.
pub(super) async fn delete_or_discard(
    content_type: ConfluenceContentType,
    id: &str,
    options: DeleteOptions,
) -> Result<String> {
    let DeleteOptions {
        confirm,
        purge,
        draft,
        dry_run,
    } = options;
    if !confirm && !dry_run {
        let tool = match content_type {
            ConfluenceContentType::Page => "confluence_delete",
            ConfluenceContentType::BlogPost => "confluence_blog_delete",
        };
        let children = if content_type.is_page() {
            " The pages and folders under it are not deleted, but move up: `dry_run: true` says \
             where."
        } else {
            ""
        };
        anyhow::bail!(
            "{tool} deletes a {content_type} — pass `confirm: true` to proceed.{children}"
        );
    }
    if draft && purge {
        anyhow::bail!(
            "`draft` and `purge` cannot be combined: a discarded draft is deleted permanently"
        );
    }
    let (client, _instance_url) = create_client()?;
    delete_or_discard_with(
        &ConfluenceApi::new(client),
        content_type,
        id,
        purge,
        draft,
        dry_run,
    )
    .await
}

/// [`delete_or_discard`] once `confirm` is checked, through `api`.
async fn delete_or_discard_with(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    purge: bool,
    draft: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        api.ensure_removal_supported(draft)?;
        // When the ID is the other content type's, the first read's error
        // names the tool that deletes it.
        let subject = api
            .hint_content_type(
                api.removal_subject(content_type, id).await,
                content_type,
                id,
                DELETE_MCP,
            )
            .await?;
        let removal = api
            .plan_content_removal(content_type, id, &subject.status, purge, draft)
            .with_context(|| {
                let verb = if draft { "Discarding" } else { "Deleting" };
                format!("{verb} {content_type} {id} would be refused")
            })?;
        return delete_dry_run_yaml(api, content_type, id, removal, subject.parent.as_ref());
    }
    let (removal, parent) = api
        .hint_content_type(
            api.plan_removal(content_type, id, purge, draft).await,
            content_type,
            id,
            DELETE_MCP,
        )
        .await?;
    api.send_removal(content_type, id, removal, parent.as_ref())
        .await?;
    let done = if draft {
        format!("Discarded {} {id}", content_type.draft_noun())
    } else {
        let note = former_parent_note(removal, parent.as_ref())
            .map(|note| format!(". {note}"))
            .unwrap_or_default();
        let done = removal.done(&format!("{content_type} {id}"), "");
        format!("{done}{note}")
    };
    // For a call cancelled during the last request (rust-works/jiraiya#625).
    TaskCall::current().record(done.clone());
    Ok(done)
}

/// `/wiki/api/v2/{pages|blogposts}/{id}`, the path an update of a
/// page or blog post is sent to.
fn content_path(content_type: ConfluenceContentType, id: &str) -> Result<String> {
    let what = match content_type {
        ConfluenceContentType::Page => "page ID",
        ConfluenceContentType::BlogPost => "blog post ID",
    };
    Ok(format!(
        "/wiki/api/v2/{}/{}",
        content_type.collection(),
        path_segment(what, id)?
    ))
}

/// Publishes draft `id`, a page or blog post, or on a dry run returns the
/// request that would.
pub(super) async fn publish_text(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    dry_run: bool,
) -> Result<String> {
    let update = api
        .plan_publish_of(content_type, id, Some(PUBLISH_MCP))
        .await?;
    let warnings = update.unchecked.as_slice();
    if dry_run {
        return dry_run_request_yaml(
            "PUT",
            content_path(content_type, id)?,
            Some(update.request_json()),
        )
        .map(|preview| prepend_warnings_key(warnings, preview));
    }
    api.send_page_update(&update).await?;
    Ok(format!(
        "{}Published {content_type} {id} ({}) as version {}.",
        warning_lines(warnings),
        update.title,
        update.version
    ))
}

/// Runs `confluence_set_owner`: refuses without `confirm` (unless a dry run)
/// before building the client.
async fn run_confluence_set_owner(params: &ConfluenceSetOwnerParams) -> Result<String> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_set_owner changes the owner of page {}, which only the new owner or an \
             administrator can change back — pass `confirm: true` to proceed.",
            params.id
        );
    }
    let (client, _url) = create_client()?;
    set_owner_text(&ConfluenceApi::new(client), params).await
}

/// Changes the owner of page `params.id`, or with `dry_run` returns the
/// request that would.
async fn set_owner_text(api: &ConfluenceApi, params: &ConfluenceSetOwnerParams) -> Result<String> {
    let change = api
        .plan_owner_change(
            &params.id,
            &params.account_id,
            params.allow_unchanged,
            on_editor_draft(params.overwrite_editor_draft),
            Some(OWNER_MCP),
        )
        .await?;
    let Some(change) = change else {
        return Ok(owner_unchanged_message(
            &params.id,
            &params.account_id,
            "set `allow_unchanged: true`",
        ));
    };
    if params.dry_run {
        let preview = dry_run_outcome_yaml(
            format!("Would change {}.", change.describe()),
            "PUT",
            change.path()?,
            Some(change.request_json()),
        )?;
        return Ok(prepend_warnings_key(&change.warnings, preview));
    }
    let kept = api.send_owner_change(&change).await?;
    Ok(format!(
        "{}{}",
        warning_lines(&change.warnings),
        change.done_message(kept)
    ))
}

/// Refuses the options of a version restore when no version is given.
pub(super) fn check_restore_params(
    content_type: ConfluenceContentType,
    params: &ConfluenceRestoreParams,
) -> Result<()> {
    if params.version.is_none()
        && (params.message.is_some()
            || params.restore_title
            || params.detach_comments
            || params.overwrite_editor_draft)
    {
        anyhow::bail!(
            "`message`, `restore_title`, `detach_comments` and `overwrite_editor_draft` apply \
             only to restoring a `version`; without one, the {content_type} is restored from the \
             trash"
        );
    }
    Ok(())
}

/// The title a version restore would bring back, as a dry run says it.
#[derive(Serialize)]
struct RestoredTitle<'a> {
    restored_title: &'a str,
}

/// Restores a page or blog post from the trash, or an earlier version of
/// it, or on a dry run returns the request that would.
pub(super) async fn restore_text(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    params: &ConfluenceRestoreParams,
) -> Result<String> {
    check_restore_params(content_type, params)?;
    let id = params.id.as_str();
    let Some(version) = params.version else {
        let update = api
            .plan_trash_restore_of(content_type, id, Some(RESTORE_MCP))
            .await?;
        // Only a page has a place in the space's tree to lose.
        let is_page = content_type == ConfluenceContentType::Page;
        let mut warnings: Vec<String> = update.unchecked.iter().cloned().collect();
        if params.dry_run {
            let path = content_path(content_type, id)?;
            let body = Some(update.request_json());
            // The request says nothing of where the page goes.
            let preview = if is_page {
                let outcome = format!(
                    "Page {id} ({}) would be restored from the trash. {RESTORED_PAGE_PLACE}",
                    update.title
                );
                dry_run_outcome_yaml(outcome, "PUT", path, body)
            } else {
                dry_run_request_yaml("PUT", path, body)
            };
            return preview.map(|preview| prepend_warnings_key(&warnings, preview));
        }
        api.send_page_update(&update).await?;
        let mut done = format!(
            "Restored {content_type} {id} ({}) from the trash.",
            update.title
        );
        if is_page {
            let move_with = format!(
                "call `confluence_move` with `page_id: \"{id}\"` and, as `target_id`, the ID \
                 of the page or folder to put it under"
            );
            let (placement, warning) = api.restored_placement(id, &move_with).await;
            warnings.extend(warning);
            done = format!("{done} {placement}");
        }
        return Ok(format!("{}{done}", warning_lines(&warnings)));
    };

    let restore = api
        .plan_version_restore_of(
            content_type,
            id,
            version,
            params.message.as_deref(),
            params.restore_title,
            Some(RESTORE_MCP),
        )
        .await?;
    let on_detach = if params.detach_comments {
        OnDetach::Allow
    } else {
        OnDetach::Refuse(Some("set `detach_comments: true`"))
    };
    let mut warnings: Vec<String> = restore.unchecked.iter().cloned().collect();
    warnings.extend(check_restore_anchors(api, &restore, on_detach).await?);
    let on_draft = on_editor_draft(params.overwrite_editor_draft);
    warnings.extend(check_restore_draft(api, &restore, on_draft).await?);
    if params.dry_run {
        // The request names only the version, not the title it brings back. A
        // key of the preview's mapping, written by the YAML serializer: JSON
        // quoting is not always YAML (a title with U+007F or U+FFFF fails to
        // parse, U+0085 reads back as a space).
        let note = match restore.restored_title.as_deref() {
            Some(restored_title) => serde_norway::to_string(&RestoredTitle { restored_title })
                .context("Failed to serialize the restored title as YAML")?,
            None => String::new(),
        };
        return dry_run_request_yaml(
            "POST",
            version_restore_path(id)?,
            Some(restore.request_json()),
        )
        .map(|preview| prepend_warnings_key(&warnings, preview + &note));
    }
    let made = api.send_version_restore(&restore).await?;
    let title = restore
        .restored_title
        .as_ref()
        .map(|title| format!(" and its title {title:?}"))
        .unwrap_or_default();
    Ok(format!(
        "{}Restored version {version}{title} of {content_type} {id} as version {made}.",
        warning_lines(&warnings)
    ))
}

/// The answer of a tool that creates, writes, deletes, publishes or restores a
/// page or blog post. A dry run's preview is capped as any answer is. Otherwise
/// `text` is plain: `warning:` lines, then what was done (a new ID, `Updated
/// …`), which the cap never cuts, so a long list of warnings does not cost the
/// record of the write (rust-works/jiraiya#568).
pub(super) fn change_result(dry_run: bool, text: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(text);
    }
    let warnings: usize = text
        .split_inclusive('\n')
        .take_while(|line| line.starts_with("warning: "))
        .map(str::len)
        .sum();
    let end = text.len();
    build_record_result(text, warnings..end)
}

/// `warning:` lines for `warnings`, to start a plain-text result. A YAML result
/// lists them under `warnings` instead (see [`prepend_warnings_key`]). Each
/// warning is one line, a line break in it (an error's response body) read as a
/// space, so that [`change_result`] tells the warnings from what was done.
pub(super) fn warning_lines(warnings: &[String]) -> String {
    let mut lines = String::new();
    for warning in warnings {
        lines.push_str("warning: ");
        lines.push_str(&warning.replace(['\r', '\n'], " "));
        lines.push('\n');
    }
    lines
}

/// Parses a `position` param (`"append"`/`"before"`/`"after"`, case-insensitive).
fn parse_move_position(raw: Option<&str>) -> Result<MovePosition> {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        None | Some("append") => Ok(MovePosition::Append),
        Some("before") => Ok(MovePosition::Before),
        Some("after") => Ok(MovePosition::After),
        Some(other) => anyhow::bail!(
            "Invalid position \"{other}\": must be \"append\", \"before\", or \"after\""
        ),
    }
}

async fn run_confluence_move(params: &ConfluenceMoveParams) -> Result<String> {
    let position = parse_move_position(params.position.as_deref())?;
    let (client, _instance_url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let cross_space = if params.allow_cross_space {
        CrossSpaceMove::Allow
    } else {
        CrossSpaceMove::Refuse(Some("set `allow_cross_space: true`"))
    };
    let moved = api
        .move_page(&params.page_id, &params.target_id, position, cross_space)
        .await?;
    to_yaml(&moved)
}

///
/// Cancelling `call` stops the download ([`run_download_until`]); it then
/// fails with [`Cancelled`], saying how many pages finished.
async fn run_confluence_download(
    params: ConfluenceDownloadParams,
    read_jira: bool,
    call: &TaskCall,
) -> Result<String> {
    if params.id.is_none() && params.space.is_none() {
        anyhow::bail!("confluence_download requires either `id` or `space`");
    }
    // Before the output directory is made, which a refused call would leave.
    crate::cli::atlassian::confluence::download::check_blog_source(
        params.blog,
        params.space.as_deref(),
    )?;
    if params.resume && params.output_dir.is_none() {
        anyhow::bail!(
            "`resume` needs `output_dir`, the directory of an earlier download: without one \
             the download goes to a new temporary directory, which holds nothing to resume"
        );
    }

    let format = parse_download_format(params.format.as_deref())?;
    let on_conflict = parse_on_conflict(params.on_conflict.as_deref())?;
    let (client, instance_url) = create_client()?;
    let api = Arc::new(ConfluenceApi::new(client));
    let output_dir = resolve_output_dir(params.output_dir)?;

    let download_params = DownloadParams {
        id: params.id,
        blog: params.blog,
        content_type_hint: DOWNLOAD_MCP,
        space: params.space,
        output_dir: output_dir.clone(),
        format,
        read_jira,
        concurrency: params.concurrency.unwrap_or(8),
        max_depth: params.max_depth.unwrap_or(0),
        title_filter: params.title_filter,
        resume: params.resume,
        include_attachments: params.include_attachments.unwrap_or(false),
        on_conflict,
        instance_url,
    };

    let downloaded = run_download_until(&api, &download_params, call.token())
        .await
        .map_err(|e| match e.downcast::<DownloadCancelled>() {
            Ok(cancelled) => Cancelled(cancelled.to_string()).into(),
            Err(e) => e,
        })?;
    build_download_summary(&output_dir, downloaded, download_params.resume)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::await_holding_lock // env lock intentionally held across await on a single-thread runtime
)]
mod tests {
    use super::*;
    use crate::cli::atlassian::confluence::download::ManifestEntry;
    use crate::mcp::warnings_yaml::parse_with_warnings;
    use std::collections::BTreeMap;

    /// Writes `content` to page `id`, as `confluence_write` does, without
    /// detaching inline comments.
    async fn run_confluence_write(
        id: &str,
        content: &str,
        format: ContentFormat,
        allow_mismatch: bool,
        ignore_version: bool,
        dry_run: bool,
    ) -> Result<String> {
        // Boxed: the future is large for the tests that hold it.
        Box::pin(write_content(
            ConfluenceContentType::Page,
            id,
            content,
            format,
            WriteOptions {
                version_message: None,
                allow_mismatch,
                ignore_version,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run,
            },
        ))
        .await
    }

    use crate::atlassian::auth::{ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL};

    /// Serialize env-backed tests — `create_client()` reads process-wide
    /// environment variables, so concurrent tests would race without a lock.
    /// Routes through the crate-wide `AUTH_ENV_MUTEX` so we don't race
    /// against env-mutating tests in other Atlassian-touching modules.
    fn env_lock() -> crate::test_support::EnvLock {
        crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct EnvGuard;

    impl EnvGuard {
        fn set(instance_url: &str) -> Self {
            std::env::set_var(ATLASSIAN_INSTANCE_URL, instance_url);
            std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
            crate::test_support::redirect_home();
            std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");
            Self
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(ATLASSIAN_INSTANCE_URL);
            std::env::remove_var(ATLASSIAN_EMAIL);
            crate::test_support::restore_home();
            std::env::remove_var(ATLASSIAN_API_TOKEN);
        }
    }

    // ── parse_format ────────────────────────────────────────────────

    #[test]
    fn parse_format_default_is_jfm() {
        assert!(matches!(parse_format(None).unwrap(), ContentFormat::Jfm));
    }

    #[test]
    fn parse_format_jfm_case_insensitive() {
        assert!(matches!(
            parse_format(Some("JFM")).unwrap(),
            ContentFormat::Jfm
        ));
    }

    #[test]
    fn parse_format_adf() {
        assert!(matches!(
            parse_format(Some("adf")).unwrap(),
            ContentFormat::Adf
        ));
    }

    #[test]
    fn parse_format_invalid_errors() {
        let err = parse_format(Some("xml")).unwrap_err();
        assert!(err.to_string().contains("Invalid format"));
    }

    // ── CommentKindSelector::parse ─────────────────────────────────

    #[test]
    fn comment_kind_selector_parse_default_is_all() {
        assert_eq!(
            CommentKindSelector::parse(None).unwrap(),
            CommentKindSelector::All
        );
        assert_eq!(
            CommentKindSelector::parse(Some("")).unwrap(),
            CommentKindSelector::All
        );
        assert_eq!(
            CommentKindSelector::parse(Some("all")).unwrap(),
            CommentKindSelector::All
        );
    }

    #[test]
    fn comment_kind_selector_parse_footer() {
        assert_eq!(
            CommentKindSelector::parse(Some("footer")).unwrap(),
            CommentKindSelector::Footer
        );
    }

    #[test]
    fn comment_kind_selector_parse_inline() {
        assert_eq!(
            CommentKindSelector::parse(Some("inline")).unwrap(),
            CommentKindSelector::Inline
        );
    }

    #[test]
    fn comment_kind_selector_parse_invalid_errors() {
        let err = CommentKindSelector::parse(Some("bogus")).unwrap_err();
        assert!(err.to_string().contains("\"footer\""));
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn comment_kind_selector_parse_trims_whitespace() {
        assert_eq!(
            CommentKindSelector::parse(Some("  footer  ")).unwrap(),
            CommentKindSelector::Footer
        );
    }

    // ── parse_comment_kind ─────────────────────────────────────────

    #[test]
    fn parse_comment_kind_footer() {
        assert_eq!(parse_comment_kind("footer").unwrap(), CommentKind::Footer);
    }

    #[test]
    fn parse_comment_kind_inline() {
        assert_eq!(parse_comment_kind("inline").unwrap(), CommentKind::Inline);
    }

    #[test]
    fn parse_comment_kind_invalid_errors() {
        let err = parse_comment_kind("all").unwrap_err();
        // `all` is not accepted here — replies endpoints are kind-specific.
        assert!(err.to_string().contains("\"footer\""));
        assert!(err.to_string().contains("all"));
    }

    #[test]
    fn parse_comment_kind_trims_whitespace() {
        assert_eq!(
            parse_comment_kind("  inline  ").unwrap(),
            CommentKind::Inline
        );
    }

    // ── parse_page_content ─────────────────────────────────────────

    #[test]
    fn parse_page_content_jfm_without_frontmatter_is_raw_markdown() {
        let content = parse_page_content("Hello world", ContentFormat::Jfm).unwrap();
        assert!(content.frontmatter.is_none());
        assert!(!content.adf.content.is_empty());
    }

    #[test]
    fn parse_page_content_jfm_with_frontmatter_is_a_document() {
        let input = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: My Page\nspace_key: ENG\n---\n\nBody\n";
        let content = parse_page_content(input, ContentFormat::Jfm).unwrap();
        assert_eq!(content.title(), Some("My Page"));
        assert!(!content.adf.content.is_empty());
    }

    #[test]
    fn parse_page_content_adf_roundtrips() {
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hi"}]}]}"#;
        let content = parse_page_content(adf_json, ContentFormat::Adf).unwrap();
        assert!(content.title().is_none());
        assert_eq!(content.adf.content.len(), 1);
    }

    #[test]
    fn parse_page_content_adf_invalid_errors() {
        assert!(parse_page_content("not json", ContentFormat::Adf).is_err());
    }

    // ── build_download_summary ─────────────────────────────────────

    #[test]
    fn build_download_summary_without_pages_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml = build_download_summary(tmp.path(), Downloaded::default(), false).unwrap();
        assert!(yaml.contains("page_count: 0"));
        assert!(!yaml.contains("old_copies"), "{yaml}");
    }

    #[test]
    fn build_download_summary_lists_only_the_pages_given() {
        let tmp = tempfile::tempdir().unwrap();
        // An earlier run's page in the manifest is not part of this result.
        std::fs::write(
            tmp.path().join("manifest.json"),
            r#"{"1": {"title": "Earlier", "path": "1-earlier/index.md"}}"#,
        )
        .unwrap();
        let entry = |title: &str, path: &str| ManifestEntry {
            title: title.to_string(),
            path: path.to_string(),
            parent_id: None,
            root: None,
        };
        let pages = BTreeMap::from([
            (
                "12345".to_string(),
                entry("Root Page", "12345-root-page/index.md"),
            ),
            ("67890".to_string(), entry("Child", "67890-child/index.md")),
        ]);

        let downloaded = Downloaded {
            pages,
            old_copies: Vec::new(),
            resumed: std::collections::BTreeSet::new(),
            contents: None,
            images_left_out: 0,
        };
        let yaml = build_download_summary(tmp.path(), downloaded, false).unwrap();
        assert!(yaml.contains("page_count: 2"), "{yaml}");
        assert!(yaml.contains("Root Page"), "{yaml}");
        assert!(yaml.contains("Child"), "{yaml}");
        assert!(!yaml.contains("Earlier"), "{yaml}");
    }

    // ── resolve_output_dir ─────────────────────────────────────────

    #[test]
    fn resolve_output_dir_keeps_the_temp_dir_it_creates() {
        let path = resolve_output_dir(None).unwrap();
        assert!(path.is_dir());
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn resolve_output_dir_uses_provided_path() {
        let tmp = tempfile::tempdir().unwrap();
        let requested = tmp.path().join("sub");
        let path = resolve_output_dir(Some(requested.to_string_lossy().to_string())).unwrap();
        assert_eq!(path, requested);
        assert!(path.exists());
    }

    #[test]
    fn parse_on_conflict_defaults_to_backup() {
        assert!(matches!(
            parse_on_conflict(None).unwrap(),
            OnConflict::Backup
        ));
        assert!(matches!(
            parse_on_conflict(Some("Backup")).unwrap(),
            OnConflict::Backup
        ));
        assert!(matches!(
            parse_on_conflict(Some("skip")).unwrap(),
            OnConflict::Skip
        ));
        assert!(matches!(
            parse_on_conflict(Some("overwrite")).unwrap(),
            OnConflict::Overwrite
        ));
        let error = parse_on_conflict(Some("keep")).unwrap_err();
        assert!(error.to_string().contains("on_conflict"), "{error}");
    }

    // ── serialize_search_results ───────────────────────────────────

    #[test]
    fn serialize_search_results_emits_yaml() {
        use crate::atlassian::confluence_types::{ConfluenceSearchResult, ConfluenceSearchResults};
        let results = ConfluenceSearchResults {
            results: vec![ConfluenceSearchResult {
                id: "12345".to_string(),
                title: "Architecture".to_string(),
                space_key: "ENG".to_string(),
                content_type: "page".to_string(),
                excerpt: Some("The architecture".to_string()),
                ..ConfluenceSearchResult::default()
            }],
            total: 1,
            has_more: false,
            total_size: Some(3),
        };
        let yaml = serialize_search_results(&results).unwrap();
        assert!(yaml.contains("12345"));
        assert!(yaml.contains("ENG"));
        assert!(yaml.contains("total: 1"));
        assert!(yaml.contains("total_size: 3"));
        assert!(yaml.contains("type: page"));
        assert!(yaml.contains("excerpt: The architecture"));
    }

    // ── render_content_item ────────────────────────────────────────

    #[test]
    fn render_content_item_jfm_and_adf() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};

        let item = ContentItem {
            id: "12345".to_string(),
            title: "Page".to_string(),
            body_adf: Some(serde_json::json!({
                "version": 1,
                "type": "doc",
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hi"}]}]
            })),
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        };

        let jfm =
            render_content_item(&item, ContentFormat::Jfm, "https://org.atlassian.net").unwrap();
        assert!(
            jfm.contains("12345"),
            "expected page id in JFM output: {jfm}"
        );
        assert!(jfm.contains("page_id"), "expected page_id field: {jfm}");

        let adf =
            render_content_item(&item, ContentFormat::Adf, "https://org.atlassian.net").unwrap();
        assert!(adf.contains("\"doc\""));
    }

    #[test]
    fn render_content_item_adf_null_body() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "1".to_string(),
            title: "t".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "S".to_string(),
                status: None,
                version: None,
                parent_id: None,
                live_doc: false,
            },
        };
        let adf = render_content_item(&item, ContentFormat::Adf, "https://org").unwrap();
        assert!(adf.contains("null"));
    }

    // ── run_confluence_read ────────────────────────────────────────

    async fn mock_page(server: &wiremock::MockServer, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id,
                "title": "Mock Page",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {
                    "atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Mocked\"}]}]}"
                    }
                }
            })))
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
        crate::test_support::mount_title_lookup(server, "98765", serde_json::json!([])).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_jfm_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let out = run_confluence_read("12345", ContentFormat::Jfm, None, None)
            .await
            .unwrap();
        assert!(out.contains("Mocked"));
        assert!(out.contains("page_id"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_adf_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let out = run_confluence_read("12345", ContentFormat::Adf, None, None)
            .await
            .unwrap();
        assert!(out.contains("\"doc\""));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_404_errors() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let err = run_confluence_read("99", ContentFormat::Jfm, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_jfm_writes_to_output_file() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("page.md");
        let output = OutputFile::prepare(out_path.to_str().unwrap(), false).unwrap();

        let summary = run_confluence_read("12345", ContentFormat::Jfm, Some(&output), None)
            .await
            .unwrap();

        let written_path = std::fs::canonicalize(&out_path).unwrap();
        let written_path = crate::utils::path::display_path(&written_path);
        assert!(summary.contains(&format!("path: {written_path}")));
        assert!(summary.contains("format: jfm"));
        assert!(summary.contains("bytes:"));
        // Inline content must NOT leak into the summary.
        assert!(!summary.contains("Mocked"));

        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("Mocked"));
        assert!(written.contains("page_id"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_adf_writes_to_output_file() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("page.json");
        let output = OutputFile::prepare(out_path.to_str().unwrap(), false).unwrap();

        let summary = run_confluence_read("12345", ContentFormat::Adf, Some(&output), None)
            .await
            .unwrap();

        assert!(summary.contains("format: adf"));
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("\"doc\""));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_output_file_invalid_path_errors() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let output = OutputFile::prepare("/nonexistent_dir_zxq/out.md", false).unwrap();
        let err = run_confluence_read("12345", ContentFormat::Jfm, Some(&output), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to write"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_replaces_output_file_only_with_overwrite() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("notes.md");
        std::fs::write(&out_path, "keep me").unwrap();
        let path_str = out_path.to_str().unwrap();

        let error = prepare_output_file(path_str, None).unwrap_err();
        assert!(error.to_string().contains("overwrite: true"), "{error}");
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "keep me");

        let output = prepare_output_file(path_str, Some(true)).unwrap();
        run_confluence_read("12345", ContentFormat::Jfm, Some(&output), None)
            .await
            .unwrap();
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("Mocked"), "{written}");
    }

    #[test]
    fn format_label_matches_expected_strings() {
        assert_eq!(format_label(&ContentFormat::Jfm), "jfm");
        assert_eq!(format_label(&ContentFormat::Adf), "adf");
    }

    /// Mocks a Confluence page whose body ADF is a JSON string instead of an
    /// ADF document — parses past the API layer (the API just stores the
    /// `Value`) but fails inside `content_item_to_document`, exercising the
    /// `?` partial on `render_content_item(...)?` in [`run_confluence_read`].
    async fn mock_page_with_bad_adf(server: &wiremock::MockServer, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Bad ADF",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 1},
                    "body": {
                        "atlas_doc_format": {
                            "value": "\"this is a JSON string, not an ADF doc\""
                        }
                    }
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_propagates_render_error() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page_with_bad_adf(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let err = run_confluence_read("12345", ContentFormat::Jfm, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse ADF"),
            "got: {err}"
        );
    }

    // ── run_confluence_search ──────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_search_returns_yaml() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "content": {"id": "12345", "type": "page", "title": "Arch", "space": {"key": "ENG"}}
                    }],
                    "totalSize": 1
                })),
            )
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let yaml = run_confluence_search("space = ENG", 20, SearchExcerpt::Highlight)
            .await
            .unwrap();
        assert!(yaml.contains("12345"));
        assert!(yaml.contains("Arch"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_search_400_errors() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("bad cql"))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let err = run_confluence_search("bogus", 20, SearchExcerpt::Highlight)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    // ── run_confluence_create ──────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_jfm_success() {
        let _lock = env_lock();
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
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("New Page".to_string()),
            content: Some("Body".to_string()),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let id = run_confluence_create(&params).await.unwrap();
        assert_eq!(id, "54321");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_adf_success() {
        let _lock = env_lock();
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
                    .set_body_json(serde_json::json!({"id": "999"})),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("ADF Page".to_string()),
            content: Some(r#"{"version":1,"type":"doc","content":[]}"#.to_string()),
            parent_id: Some("11111".to_string()),
            format: Some("adf".to_string()),
            unlink_media: false,
            dry_run: false,
        };
        let id = run_confluence_create(&params).await.unwrap();
        assert_eq!(id, "999");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_rejects_invalid_adf_nesting() {
        // Issue #714: validation runs before any HTTP call. No EnvGuard
        // needed because the function returns before reaching create_client().
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("Bad".to_string()),
            content: Some(
                ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::".to_string(),
            ),
            parent_id: None,
            format: Some("jfm".to_string()),
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_rejects_invalid_adf_nesting() {
        // Issue #714: validation runs before any HTTP call.
        let bad_jfm = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        let err = run_confluence_write("12345", bad_jfm, ContentFormat::Jfm, false, false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    /// A body linking `docs` to an address holding U+0001, as JFM and as ADF.
    const CONTROL_JFM: &str = "See [docs](<https://example.com/a\u{1}b>).";
    const CONTROL_ADF: &str = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"docs","marks":[{"type":"link","attrs":{"href":"https://example.com/a\u0001b"}}]}]}]}"#;

    /// Asserts `err` is the refusal of [`CONTROL_JFM`] or [`CONTROL_ADF`].
    fn assert_control_refusal(err: &anyhow::Error) {
        let msg = err.to_string();
        assert!(
            msg.contains("the link \"docs\" holds U+0001 in its `href`"),
            "{msg}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_refuses_a_control_character_before_any_request() {
        // Issue #253: Confluence refuses the body with an HTTP 400 naming
        // nothing, so it is refused before a client is built.
        for (content, format) in [(CONTROL_JFM, "jfm"), (CONTROL_ADF, "adf")] {
            for dry_run in [false, true] {
                let format = parse_format(Some(format)).unwrap();
                let err = run_confluence_write("12345", content, format, dry_run, false, false)
                    .await
                    .unwrap_err();
                assert_control_refusal(&err);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_refuses_a_control_character_before_any_request() {
        // Issue #253, in both modes.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());

        let doc = format!(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: T\nspace_key: ENG\n---\n\n{CONTROL_JFM}\n"
        );
        let mut from_content = confluence_create_doc_params("", None);
        from_content.document = None;
        from_content.space_key = Some("ENG".to_string());
        from_content.title = Some("T".to_string());
        from_content.content = Some(CONTROL_ADF.to_string());
        from_content.format = Some("adf".to_string());
        for params in [confluence_create_doc_params(&doc, None), from_content] {
            let err = run_confluence_create(&params).await.unwrap_err();
            assert_control_refusal(&err);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_invalid_adf_errors() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("Bad".to_string()),
            content: Some("not json".to_string()),
            parent_id: None,
            format: Some("adf".to_string()),
            unlink_media: false,
            dry_run: false,
        };
        assert!(run_confluence_create(&params).await.is_err());
    }

    // ── run_confluence_create: #1058 document (frontmatter) round-trip ──────

    /// Builds a document-path `ConfluenceCreateParams` with an optional override.
    fn confluence_create_doc_params(
        document: &str,
        space_key: Option<&str>,
    ) -> ConfluenceCreateParams {
        ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: Some(document.to_string()),
            space_key: space_key.map(String::from),
            title: None,
            content: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        }
    }

    async fn mount_space_and_page(server: &wiremock::MockServer, page_id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": page_id })),
            )
            .mount(server)
            .await;
        crate::test_support::mount_title_lookup(server, "98765", serde_json::json!([])).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_from_document_resolves_space_and_title() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());

        // A document read from the site it is created on draws no warning.
        let doc = format!(
            "---\ntype: confluence\ninstance: {}/\npage_id: '7'\ntitle: Round-tripped\n\
             space_key: ENG\n---\n\nBody from document\n",
            server.uri()
        );
        let id = run_confluence_create(&confluence_create_doc_params(&doc, None))
            .await
            .unwrap();
        assert_eq!(id, "54321");
        assert!(!id.contains("warning:"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_reports_what_confluence_changes_in_links() {
        // Issues #124 and #204: a create warns, in both modes, and still sends
        // the links as written.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());

        let body = "[desk](tel:+1555 \"Desk\")";
        let doc = format!("---\ntype: confluence\ntitle: T\nspace_key: ENG\n---\n\n{body}\n");
        let mut from_content = confluence_create_doc_params("", None);
        from_content.document = None;
        from_content.space_key = Some("ENG".to_string());
        from_content.title = Some("T".to_string());
        from_content.content = Some(body.to_string());
        for params in [confluence_create_doc_params(&doc, None), from_content] {
            let (id, warnings) =
                crate::atlassian::warnings::collect(run_confluence_create(&params)).await;
            assert_eq!(id.unwrap(), "54321");
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings[0].contains("link titles"), "{warnings:?}");
            assert!(warnings[1].contains("\"desk\" as `#`"), "{warnings:?}");
        }
        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .map(|r| sent_adf(&r.body_json().unwrap()))
            .collect();
        assert_eq!(sent.len(), 2);
        for adf in sent {
            let mark = &adf["content"][0]["content"][0]["marks"][0];
            assert_eq!(mark["attrs"]["href"], "tel:+1555", "{adf}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_takes_what_the_document_leaves_out_from_parameters() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        crate::test_support::mount_parent(&server, "42", "current", 98765, "ENG").await;
        let _env = EnvGuard::set(&server.uri());

        for document in [
            "---\ntype: confluence\n---\n\nBody from document\n",
            "---\ntype: confluence\nparent_id: 42\n---\n\nBody from document\n",
            "Body from document\n",
        ] {
            let params = ConfluenceCreateParams {
                title: Some("New page".to_string()),
                ..confluence_create_doc_params(document, Some("ENG"))
            };
            let id = run_confluence_create(&params).await.unwrap();
            assert_eq!(id, "54321", "{document:?}");
        }
        let posted: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(posted.len(), 3);
        for body in &posted {
            assert_eq!(body["title"], "New page");
            assert_eq!(body["spaceId"], "98765");
            assert!(body["body"]["value"]
                .as_str()
                .unwrap()
                .contains("Body from document"));
        }
        // An integer `parent_id` is sent as the ID it names.
        assert_eq!(posted[1]["parentId"], "42");

        // Missing from both, the value is named.
        let err = run_confluence_create(&confluence_create_doc_params(
            "---\ntype: confluence\nspace_key: ENG\n---\n\nBody\n",
            None,
        ))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("`title` parameter"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_takes_a_partial_document() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let partial =
            "---\ntype: confluence\ntitle: T\npage_id: 12345\nversion: '1'\n---\n\nbody\n";
        let yaml = run_confluence_write("12345", partial, ContentFormat::Jfm, false, false, true)
            .await
            .unwrap();
        assert!(yaml.contains("title: T"), "{yaml}");

        // A document naming another site is still refused.
        let other_site =
            "---\ntype: confluence\ninstance: https://other.example.net\npage_id: 12345\n---\n\nbody\n";
        let err = run_confluence_write("12345", other_site, ContentFormat::Jfm, false, false, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("other.example.net"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_reads_content_from_path() {
        // Issue #1093: the page body may come from `content_path` on disk.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("body.md");
        std::fs::write(&path, "Body from disk").unwrap();

        let params = ConfluenceCreateParams {
            document: None,
            document_path: None,
            space_key: Some("ENG".to_string()),
            title: Some("New Page".to_string()),
            content: None,
            content_path: Some(path.to_str().unwrap().to_string()),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let id = run_confluence_create(&params).await.unwrap();
        assert_eq!(id, "54321");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_reads_document_from_path() {
        // The full JFM `document` may also come from disk via `document_path`.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("doc.md");
        std::fs::write(
            &path,
            "---\ntype: confluence\ntitle: From Disk\nspace_key: ENG\n---\n\nBody\n",
        )
        .unwrap();

        let params = ConfluenceCreateParams {
            document: None,
            document_path: Some(path.to_str().unwrap().to_string()),
            space_key: None,
            title: None,
            content: None,
            content_path: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let id = run_confluence_create(&params).await.unwrap();
        assert_eq!(id, "54321");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_content_and_content_path_conflict_errors() {
        // Both inline and path supplied → error before any client/HTTP.
        let params = ConfluenceCreateParams {
            document: None,
            document_path: None,
            space_key: Some("ENG".to_string()),
            title: Some("T".to_string()),
            content: Some("inline".to_string()),
            content_path: Some("/tmp/whatever.md".to_string()),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `content` or `content_path`, not both"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_document_and_document_path_conflict_errors() {
        // Both document sources supplied → error from the `document` resolution
        // before any client/HTTP (covers the document-side path branch).
        let params = ConfluenceCreateParams {
            document: Some("---\ntype: confluence\n---\n\nB\n".to_string()),
            document_path: Some("/tmp/whatever.md".to_string()),
            space_key: None,
            title: None,
            content: None,
            content_path: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `document` or `document_path`, not both"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_document_param_override_warns_in_text() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());

        let doc = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: T\nspace_key: OLD\n---\n\nBody\n";
        let text = run_confluence_create(&confluence_create_doc_params(doc, Some("NEW")))
            .await
            .unwrap();
        assert!(text.contains("warning:"));
        assert!(text.contains("OLD"));
        assert!(text.contains("NEW"));
        assert!(text.contains("54321"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_document_and_content_errors() {
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: Some(
                "---\ntype: confluence\ninstance: https://o.net\ntitle: T\nspace_key: ENG\n---\n\nB\n"
                    .to_string(),
            ),
            space_key: None,
            title: None,
            content: Some("conflicting".to_string()),
            parent_id: None,
            format: None,
                    unlink_media: false,
                    dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err
            .to_string()
            .contains("Provide either `document` or `content`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_document_rejects_jira_frontmatter() {
        let doc = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: T\n---\n\nB\n";
        let err = run_confluence_create(&confluence_create_doc_params(doc, None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("JIRA"));
    }

    // ── #277: frontmatter in `content`, and a document from another site ──

    /// A `content`-mode create of `content` with a space and title.
    fn confluence_create_content_params(content: &str) -> ConfluenceCreateParams {
        ConfluenceCreateParams {
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("T".to_string()),
            content: Some(content.to_string()),
            ..confluence_create_doc_params("", None)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_refuses_frontmatter_in_content_before_any_request() {
        // A `parent_id` in `content` made the page at the space root.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        for content in [
            "---\ntype: confluence\nparent_id: 42\n---\n\nBody\n",
            "---\ninstance: https://example.atlassian.net\n---\nBody\n",
            "---\ntype: jira\nkey: PROJ-1\n---\nBody\n",
        ] {
            for (dry_run, space_key) in [(false, Some("ENG")), (true, None)] {
                let mut params = confluence_create_content_params(content);
                params.dry_run = dry_run;
                // Refused first, even when the space it may carry is missing.
                params.space_key = space_key.map(String::from);
                let err = run_confluence_create(&params).await.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "`content` opens with a JFM frontmatter block, which `content` does not \
                     read: pass a `type: confluence` document as `document` (or \
                     `document_path`) to create from its frontmatter, or remove the block to \
                     create from the body alone",
                    "{content:?}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_takes_content_opening_with_a_rule_or_as_adf() {
        // A horizontal rule is not frontmatter, and an ADF body has none.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        for (content, format) in [
            ("---\nNote: read this\n---\n", None),
            (r#"{"version":1,"type":"doc","content":[]}"#, Some("adf")),
        ] {
            let mut params = confluence_create_content_params(content);
            params.format = format.map(String::from);
            params.dry_run = true;
            let yaml = run_confluence_create(&params).await.unwrap();
            assert!(yaml.contains("path: /wiki/api/v2/pages"), "{yaml}");
        }
    }

    const OTHER_SITE_DOC: &str = "---\ntype: confluence\ninstance: https://other.example.net\n\
                                  title: T\nspace_key: ENG\n---\n\nBody\n";

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_refuses_a_parent_from_another_site_before_any_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let doc = OTHER_SITE_DOC.replace("space_key: ENG\n", "space_key: ENG\nparent_id: 42\n");
        for dry_run in [false, true] {
            let params = ConfluenceCreateParams {
                dry_run,
                ..confluence_create_doc_params(&doc, None)
            };
            let err = run_confluence_create(&params)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(
                    "Refusing to create the page under parent 42: the document's `instance` is \
                     https://other.example.net, but the page is being created on http://"
                ),
                "dry_run={dry_run}: {err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_warns_of_a_document_from_another_site() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_space_and_page(&server, "54321").await;
        let _env = EnvGuard::set(&server.uri());
        let warning = format!(
            "the document's `instance` is https://other.example.net, but it is being created on \
             {}",
            server.uri()
        );
        let (text, warnings) = crate::atlassian::warnings::collect(run_confluence_create(
            &confluence_create_doc_params(OTHER_SITE_DOC, None),
        ))
        .await;
        assert_eq!(text.unwrap(), "54321");
        assert_eq!(warnings, std::slice::from_ref(&warning));
        let params = ConfluenceCreateParams {
            dry_run: true,
            ..confluence_create_doc_params(OTHER_SITE_DOC, None)
        };
        let (yaml, warnings) =
            crate::atlassian::warnings::collect(run_confluence_create(&params)).await;
        assert!(yaml.unwrap().starts_with("dry_run: true"));
        assert_eq!(warnings, std::slice::from_ref(&warning));
        // An explicit parent is not the document's: it is created, with the
        // warning.
        let doc = OTHER_SITE_DOC.replace("space_key: ENG\n", "space_key: ENG\nparent_id: 42\n");
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        let params = ConfluenceCreateParams {
            parent_id: Some("11111".to_string()),
            ..confluence_create_doc_params(&doc, None)
        };
        let (text, warnings) =
            crate::atlassian::warnings::collect(run_confluence_create(&params)).await;
        assert!(text.unwrap().ends_with("54321"));
        assert_eq!(warnings, [warning]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_reports_another_site_when_the_create_fails() {
        // The warning reaches the caller with the error the create ends in.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let (result, warnings) = crate::atlassian::warnings::collect(run_confluence_create(
            &confluence_create_doc_params(OTHER_SITE_DOC, None),
        ))
        .await;
        assert!(result.is_err());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    // ── #530: media Confluence cannot find ──────────────────────────

    /// An ADF image as Confluence reads one whose attachment it cannot find.
    const UNKNOWN_MEDIA_ADF: &str = r#"{"version":1,"type":"doc","content":[{"type":"mediaSingle","content":[{"type":"media","attrs":{"type":"file","id":"UNKNOWN_MEDIA_ID","collection":""}}]}]}"#;

    /// Creates of a body holding media Confluence cannot find: as a
    /// `document`, as JFM `content` and as ADF `content`.
    fn unknown_media_creates() -> [ConfluenceCreateParams; 3] {
        let image = UNKNOWN_MEDIA[1];
        let document =
            format!("---\ntype: confluence\ntitle: Copy\nspace_key: ENG\n---\n\n{image}\n");
        let content = |body: &str, format: Option<&str>| ConfluenceCreateParams {
            title: Some("Copy".to_string()),
            format: format.map(String::from),
            ..confluence_create_content_params(body)
        };
        [
            confluence_create_doc_params(&document, None),
            content(image, None),
            content(UNKNOWN_MEDIA_ADF, Some("adf")),
        ]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_refuses_media_confluence_cannot_find_before_any_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        for dry_run in [false, true] {
            for mut params in unknown_media_creates() {
                params.dry_run = dry_run;
                let err = make_server()
                    .confluence_create(Parameters(params.into()))
                    .await
                    .unwrap_err();
                assert!(
                    err.message.starts_with(
                        "Refusing to create page \"Copy\": its body holds an image whose"
                    ),
                    "{}",
                    err.message
                );
                assert!(
                    err.message
                        .ends_with("To unlink it anyway, set `unlink_media: true`"),
                    "{}",
                    err.message
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_unlinks_media_when_asked_and_says_so() {
        let _lock = env_lock();
        let warning = "Confluence stores an image whose attachment it cannot find as \
                       `UNKNOWN_ATTACHMENT`, leaving a broken reference";
        for dry_run in [false, true] {
            for mut params in unknown_media_creates() {
                let server = wiremock::MockServer::start().await;
                mount_space_and_page(&server, "54321").await;
                let _env = EnvGuard::set(&server.uri());
                params.unlink_media = true;
                params.dry_run = dry_run;
                let (result, reported) =
                    crate::atlassian::warnings::collect(run_confluence_create(&params)).await;
                let text = result.unwrap();
                let posted: Vec<serde_json::Value> = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == wiremock::http::Method::POST)
                    .map(|r| r.body_json().unwrap())
                    .collect();
                if dry_run {
                    let (_, listed) = parse_with_warnings(&text);
                    assert_eq!(listed, [warning]);
                    assert!(reported.is_empty(), "{reported:?}");
                    assert!(posted.is_empty(), "{posted:?}");
                } else {
                    assert_eq!(text, "54321");
                    assert_eq!(reported, [warning]);
                    assert_eq!(posted.len(), 1, "{posted:?}");
                    let body = posted[0]["body"]["value"].as_str().unwrap();
                    assert!(body.contains("\"id\":\"UNKNOWN_MEDIA_ID\""), "{body}");
                }
            }
        }
    }

    // ── #581: media of another page's attachments ───────────────────

    /// Creates of a body holding an image of page 111's attachment, as a read
    /// of that page gives it: as a `document`, as JFM `content` and as ADF
    /// `content`.
    fn borrowed_media_creates() -> [ConfluenceCreateParams; 3] {
        let image = "![](){type=file id=bbb collection=contentId-111}";
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"mediaSingle","content":[{"type":"media","attrs":{"type":"file","id":"bbb","collection":"contentId-111"}}]}]}"#;
        let document =
            format!("---\ntype: confluence\ntitle: Copy\nspace_key: ENG\n---\n\n{image}\n");
        let content = |body: &str, format: Option<&str>| ConfluenceCreateParams {
            title: Some("Copy".to_string()),
            format: format.map(String::from),
            ..confluence_create_content_params(body)
        };
        [
            confluence_create_doc_params(&document, None),
            content(image, None),
            content(adf, Some("adf")),
        ]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_refuses_another_pages_media_before_any_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        for dry_run in [false, true] {
            for mut params in borrowed_media_creates() {
                params.dry_run = dry_run;
                let err = make_server()
                    .confluence_create(Parameters(params.into()))
                    .await
                    .unwrap_err();
                assert!(
                    err.message.starts_with(
                        "Refusing to create page \"Copy\": its body holds an image with file ID \
                         \"bbb\" from content 111, which the new page would not show"
                    ),
                    "{}",
                    err.message
                );
                assert!(
                    err.message
                        .ends_with("To create the page anyway, set `unlink_media: true`"),
                    "{}",
                    err.message
                );
            }
        }
        // A draft takes uploads too, so is offered the same ways.
        let draft = confluence_create_doc_params(
            "---\ntype: confluence\ntitle: Copy\nspace_key: ENG\nstatus: draft\n---\n\n\
             ![](){type=file id=bbb collection=contentId-111}\n",
            None,
        );
        let err = run_confluence_create(&draft).await.unwrap_err().to_string();
        assert!(
            err.contains("or create the page anyway and then upload a file of the same name"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_sends_another_pages_media_when_asked_and_says_so() {
        let _lock = env_lock();
        for dry_run in [false, true] {
            for mut params in borrowed_media_creates() {
                let server = wiremock::MockServer::start().await;
                mount_space_and_page(&server, "54321").await;
                let _env = EnvGuard::set(&server.uri());
                params.unlink_media = true;
                params.dry_run = dry_run;
                let (result, reported) =
                    crate::atlassian::warnings::collect(run_confluence_create(&params)).await;
                let text = result.unwrap();
                let posted: Vec<serde_json::Value> = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == wiremock::http::Method::POST)
                    .map(|r| r.body_json().unwrap())
                    .collect();
                let warnings = if dry_run {
                    assert!(posted.is_empty(), "{posted:?}");
                    assert!(reported.is_empty(), "{reported:?}");
                    parse_with_warnings(&text).1
                } else {
                    assert_eq!(text, "54321");
                    assert_eq!(posted.len(), 1, "{posted:?}");
                    let body = posted[0]["body"]["value"].as_str().unwrap();
                    assert!(body.contains("\"collection\":\"contentId-111\""), "{body}");
                    reported
                };
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(
                    warnings[0].starts_with("Confluence keeps an image with file ID \"bbb\""),
                    "{warnings:?}"
                );
            }
        }
    }

    // The non-document (explicit-fields) path required-field errors short-circuit
    // before any client/HTTP, so they need no env or mock.

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_requires_space_key() {
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: None,
            title: None,
            content: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err.to_string().contains("`space_key` is required"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_requires_title() {
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: None,
            content: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err.to_string().contains("`title` is required"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_requires_content() {
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("T".to_string()),
            content: None,
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err.to_string().contains("`content` is required"));
    }

    // ── run_confluence_write ───────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_jfm_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        // GET to fetch current version
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Old",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&server)
            .await;
        // PUT to update
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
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
        let _env = EnvGuard::set(&server.uri());

        let result =
            run_confluence_write("12345", "New body", ContentFormat::Jfm, false, false, false)
                .await;
        assert!(result.is_ok(), "got: {result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_adf_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Old",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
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
        let _env = EnvGuard::set(&server.uri());

        let adf_json = r#"{"version":1,"type":"doc","content":[]}"#;
        let result =
            run_confluence_write("12345", adf_json, ContentFormat::Adf, false, false, false).await;
        assert!(result.is_ok(), "got: {result:?}");
    }

    // ── run_confluence_delete ──────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_delete_requires_confirm() {
        let params = ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: false,
            purge: None,
            draft: None,
            dry_run: false,
            ..Default::default()
        };
        let err = run_confluence_delete(&params).await.unwrap_err();
        assert!(err.to_string().contains("confirm"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_delete_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_status(&server, "12345", "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: true,
            purge: None,
            draft: None,
            dry_run: false,
            ..Default::default()
        };
        assert!(run_confluence_delete(&params).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_delete_purge_success() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_status(&server, "12345", "trashed").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("purge", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: true,
            purge: Some(true),
            draft: None,
            dry_run: false,
            ..Default::default()
        };
        assert!(run_confluence_delete(&params).await.is_ok());
    }

    // ── run_confluence_download ────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_download_requires_id_or_space() {
        let params = ConfluenceDownloadParams {
            id: None,
            blog: false,
            space: None,
            output_dir: None,
            title_filter: None,
            concurrency: None,
            max_depth: None,
            format: None,
            include_attachments: None,
            on_conflict: None,
            resume: false,
        };
        let err = run_confluence_download(params, true, &TaskCall::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("`id` or `space`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_download_single_page_returns_manifest() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;

        // Root page lookup
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Root Page",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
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
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let _env = EnvGuard::set(&server.uri());
        let tmp = tempfile::tempdir().unwrap();

        let params = ConfluenceDownloadParams {
            id: Some("12345".to_string()),
            blog: false,
            space: None,
            output_dir: Some(tmp.path().to_string_lossy().to_string()),
            title_filter: None,
            concurrency: Some(1),
            max_depth: None,
            format: None,
            include_attachments: None,
            on_conflict: None,
            resume: false,
        };

        let summary = run_confluence_download(params, true, &TaskCall::default())
            .await
            .unwrap();
        assert!(summary.contains("page_count: 1"));
        assert!(summary.contains("Root Page"));
    }

    /// A `confluence_download` call made through the server links every HTTP
    /// record it causes to its invocation, including the page and attachment
    /// requests its download tasks send from other tasks
    /// (rust-works/jiraiya#406).
    #[tokio::test(flavor = "current_thread")]
    async fn a_download_through_the_server_links_every_request_to_its_invocation() {
        use crate::request_log::{test_sink, RecordKind};
        use rmcp::{model::CallToolRequestParams, service::ServiceExt};

        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        // A page ID no other test uses, to find this call's records by.
        mock_page(&server, "406001").await;
        for (path, body) in [
            (
                "/wiki/api/v2/pages/406001/direct-children",
                serde_json::json!({"results": []}),
            ),
            (
                "/wiki/api/v2/pages/406001/attachments",
                serde_json::json!({"results": [{
                    "id": "att-1",
                    "title": "a.txt",
                    "downloadLink": "/download/attachments/406001/a.txt"
                }]}),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        let attachment = "/wiki/download/attachments/406001/a.txt";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(attachment))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("text"))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        let tmp = tempfile::tempdir().unwrap();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mcp, client) = tokio::join!(
            crate::mcp::JiraiyaServer::new().serve(server_io),
            ().serve(client_io)
        );
        let (mcp, client) = (mcp.unwrap(), client.unwrap());
        let result = client
            .call_tool(
                CallToolRequestParams::new("confluence_download").with_arguments(
                    serde_json::json!({
                        "id": "406001",
                        "output_dir": tmp.path().to_string_lossy(),
                        "include_attachments": true,
                        "concurrency": 2,
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await
            .unwrap();
        client.cancel().await.unwrap();
        let _ = mcp.waiting().await;
        assert!(!result.is_error.unwrap_or(false), "{result:?}");
        let saved = tmp.path().join("406001-mock-page/attachments/a.txt");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "text");

        // Every record naming the page, from whichever task, has one invocation.
        let ids: std::collections::BTreeSet<_> = test_sink::records_matching(|record| {
            record
                .url
                .as_deref()
                .is_some_and(|url| url.contains("/406001"))
        })
        .into_iter()
        .map(|record| record.invocation_id)
        .collect();
        assert_eq!(ids.len(), 1, "linked to more than one invocation: {ids:?}");
        let records = test_sink::records_for(ids.first().unwrap());
        let invocation = records
            .iter()
            .find(|record| record.kind == RecordKind::Invocation)
            .expect("the call's invocation record");
        assert_eq!(invocation.mcp_tool.as_deref(), Some("confluence_download"));
        assert!(records
            .iter()
            .all(|record| record.mcp_tool.as_deref() == Some("confluence_download")));
        // And it holds every request the site received, the attachment's too.
        let mut logged: Vec<_> = records
            .iter()
            .filter(|record| record.kind == RecordKind::Http)
            .filter_map(|record| record.url.as_deref())
            .map(|url| url.trim_start_matches(&server.uri()).to_string())
            .collect();
        let mut received: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url[url::Position::BeforePath..].to_string())
            .collect();
        logged.sort();
        received.sort();
        assert_eq!(logged, received);
        assert!(
            received.iter().any(|url| url.ends_with(attachment)),
            "{received:?}"
        );
    }

    // ── run_confluence_write with a document ───────────────────────

    /// Mounts page `12345` and its space, accepting updates, then writes the
    /// document `frontmatter` describes to it. `INSTANCE` in the frontmatter
    /// stands for the mock site. Returns the result and the updates sent. The
    /// caller holds [`env_lock`].
    async fn write_document(
        frontmatter: &str,
        allow_mismatch: bool,
        dry_run: bool,
    ) -> (Result<String>, Vec<serde_json::Value>) {
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let content =
            format!("---\n{frontmatter}\n---\n\nBody\n").replace("INSTANCE", &server.uri());
        let result = run_confluence_write(
            "12345",
            &content,
            ContentFormat::Jfm,
            allow_mismatch,
            false,
            dry_run,
        )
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

    const OWN_PAGE: &str =
        "type: confluence\ninstance: INSTANCE\npage_id: '12345'\ntitle: New Title\nspace_key: ENG";

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_sends_the_documents_title() {
        let _lock = env_lock();
        let (result, sent) = write_document(OWN_PAGE, false, false).await;
        let report = result.unwrap();
        assert!(
            report.contains("Title: New Title (was: Mock Page)"),
            "{report}"
        );
        assert_eq!(sent[0]["title"], "New Title");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_refuses_another_pages_document() {
        let _lock = env_lock();
        let other = OWN_PAGE.replace("'12345'", "'999'");
        for dry_run in [false, true] {
            let (result, sent) = write_document(&other, false, dry_run).await;
            let message = result.unwrap_err().to_string();
            assert!(message.contains("`page_id` is 999"), "{message}");
            assert!(message.contains("allow_mismatch"), "{message}");
            assert!(sent.is_empty());
        }
    }

    /// A blog post's document written to a blog post's ID with
    /// `confluence_write` is refused, naming `confluence_blog_write` rather
    /// than `allow_mismatch`, which cannot write it; a page's keeps its way
    /// out.
    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_names_the_blog_tool_for_a_blog_posts_id() {
        let _lock = env_lock();
        let post = format!(
            "---\n{}\n---\n\nBody\n",
            OWN_PAGE.replace("page_id", "content_type: blogpost\npage_id")
        );
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_read_as_the_other_type(
                &server,
                "12345",
                ConfluenceContentType::Page,
            )
            .await;
            let _env = EnvGuard::set(&server.uri());
            let content = post.replace("INSTANCE", &server.uri());
            let message =
                run_confluence_write("12345", &content, ContentFormat::Jfm, false, false, dry_run)
                    .await
                    .unwrap_err()
                    .to_string();
            assert_eq!(
                message,
                "12345 is a blog post, not a page: use `confluence_blog_write` for a blog post"
            );
        }

        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        crate::test_support::mount_content_type(&server, "12345", Some("page")).await;
        let _env = EnvGuard::set(&server.uri());
        let content = post.replace("INSTANCE", &server.uri());
        let message =
            run_confluence_write("12345", &content, ContentFormat::Jfm, false, false, false)
                .await
                .unwrap_err()
                .to_string();
        assert!(message.contains("allow_mismatch"), "{message}");
    }

    /// A document saved with CRLF line endings, a byte-order mark or a leading
    /// blank line is still a document, so it gets the same page checks.
    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_reads_a_resaved_document_as_a_document() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let own = format!("---\n{OWN_PAGE}\n---\n\nBody\n").replace("INSTANCE", &server.uri());
        let other = own.replace("'12345'", "'999'");
        let resaved = |doc: &str| {
            let crlf = doc.replace('\n', "\r\n");
            [format!("\u{feff}{doc}"), format!("\n{doc}"), crlf]
        };

        for content in resaved(&other) {
            let err =
                run_confluence_write("12345", &content, ContentFormat::Jfm, false, false, false)
                    .await
                    .unwrap_err();
            assert!(err.to_string().contains("`page_id` is 999"), "{err}");
        }
        for content in resaved(&own) {
            run_confluence_write("12345", &content, ContentFormat::Jfm, false, false, false)
                .await
                .unwrap();
        }

        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent.len(), 3);
        for update in sent {
            assert_eq!(update["title"], "New Title");
            assert_eq!(sent_adf(&update), paragraph_adf("Body"));
        }
    }

    /// The ADF a request carries under `body.value`, without the `localId`s.
    fn sent_adf(request: &serde_json::Value) -> serde_json::Value {
        serde_json::from_str(request["body"]["value"].as_str().unwrap()).unwrap()
    }

    fn paragraph_adf(text: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        })
    }

    #[test]
    fn parse_page_content_drops_a_bom_from_raw_markdown() {
        let content = parse_page_content("\u{feff}# Hello", ContentFormat::Jfm).unwrap();
        assert!(content.frontmatter.is_none());
        assert_eq!(content.adf.content[0].node_type, "heading");
    }

    #[tokio::test]
    async fn comment_tools_send_a_documents_body_without_its_frontmatter() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "the anchored phrase").await;
        for endpoint in [
            "/wiki/api/v2/footer-comments",
            "/wiki/api/v2/inline-comments",
        ] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(endpoint))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "c9"})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let document = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: T\nspace_key: ENG\n---\n\nBody\n";
        let api = phase2d_mock_api(&server);
        add_comment_result(&api, ConfluenceContentType::Page, "12345", document, false)
            .await
            .unwrap();
        add_inline_comment_result(
            &api,
            ConfluenceContentType::Page,
            "12345",
            document,
            "the anchored phrase",
            None,
            false,
        )
        .await
        .unwrap();
        edit_comment_result(&api, "c9", CommentKind::Footer, document, None, false)
            .await
            .unwrap();

        let sent: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent.len(), 3);
        for request in sent {
            assert_eq!(sent_adf(&request), paragraph_adf("Body"), "{request}");
        }
    }

    #[tokio::test]
    async fn comment_tools_report_what_confluence_changes_in_links() {
        // Issues #124 and #204, for every comment body.
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "the anchored phrase").await;
        for endpoint in [
            "/wiki/api/v2/footer-comments",
            "/wiki/api/v2/inline-comments",
        ] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(endpoint))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "c9", "parentCommentId": "c1"})),
                )
                .mount(&server)
                .await;
        }
        for (verb, endpoint) in [
            ("GET", "/wiki/api/v2/footer-comments/c9"),
            ("GET", "/wiki/api/v2/footer-comments/c1"),
            ("PUT", "/wiki/api/v2/footer-comments/c9"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method(verb))
                .and(wiremock::matchers::path(endpoint))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "c9",
                        "version": {"number": 1},
                        "body": {"atlas_doc_format": {"value": "{}"}}
                    }),
                ))
                .mount(&server)
                .await;
        }

        // Issue #292: a comment replaces a bare fragment with its own address.
        let body = "[a](https://example.com \"t\") and [b](a b) and [c](#top)";
        let api = phase2d_mock_api(&server);
        let (add, add_warnings) = crate::atlassian::warnings::collect(add_comment_result(
            &api,
            ConfluenceContentType::Page,
            "12345",
            body,
            false,
        ))
        .await;
        let (inline, inline_warnings) =
            crate::atlassian::warnings::collect(add_inline_comment_result(
                &api,
                ConfluenceContentType::Page,
                "12345",
                body,
                "the anchored phrase",
                None,
                false,
            ))
            .await;
        let (reply, reply_warnings) = crate::atlassian::warnings::collect(reply_comment_result(
            &api,
            "c1",
            CommentKind::Footer,
            body,
            false,
        ))
        .await;
        let (edit, edit_warnings) = crate::atlassian::warnings::collect(edit_comment_result(
            &api,
            "c9",
            CommentKind::Footer,
            body,
            None,
            false,
        ))
        .await;
        for result in [add, inline, reply, edit] {
            result.unwrap();
        }
        for warnings in [add_warnings, inline_warnings, reply_warnings, edit_warnings] {
            assert_eq!(warnings.len(), 3, "{warnings:?}");
            assert!(warnings[0].contains("link titles"), "{warnings:?}");
            assert!(warnings[1].contains("\"b\" as `#`"), "{warnings:?}");
            assert!(
                warnings[2].contains("\"c\" with the comment's own address"),
                "{warnings:?}"
            );
        }
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .count();
        assert_eq!(sent, 4);
    }

    #[tokio::test]
    async fn comment_tools_refuse_a_control_character_before_any_request() {
        // Issue #253, for every comment body.
        let server = wiremock::MockServer::start().await;
        let api = phase2d_mock_api(&server);
        let page = ConfluenceContentType::Page;
        let results = [
            add_comment_result(&api, page, "12345", CONTROL_JFM, false).await,
            add_inline_comment_result(&api, page, "12345", CONTROL_JFM, "x", None, false).await,
            reply_comment_result(&api, "c1", CommentKind::Footer, CONTROL_JFM, false).await,
            edit_comment_result(&api, "c9", CommentKind::Footer, CONTROL_JFM, None, false).await,
        ];
        for result in results {
            assert_control_refusal(&result.unwrap_err());
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_allow_mismatch_applies_title_and_body_with_a_warning() {
        let _lock = env_lock();
        let other = OWN_PAGE.replace("'12345'", "'999'");
        let (result, sent) = write_document(&other, true, false).await;
        assert!(result.unwrap().starts_with("warning: "));
        assert_eq!(sent[0]["id"], "12345");
        assert_eq!(sent[0]["title"], "New Title");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_allow_mismatch_warns_on_borrowed_references() {
        let _lock = env_lock();
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            mock_page(&server, "12345").await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                )
                .mount(&server)
                .await;
            let _env = EnvGuard::set(&server.uri());

            let other = OWN_PAGE.replace("'12345'", "'999'");
            let content = format!(
                "---\n{other}\n---\n\n\
                 [note]{{annotation-id=\"borrowed-ann\" annotation-type=inlineComment}}\n\n\
                 ![img](){{type=file id=borrowed-file collection=contentId-999}}\n"
            )
            .replace("INSTANCE", &server.uri());
            let output =
                run_confluence_write("12345", &content, ContentFormat::Jfm, true, false, dry_run)
                    .await
                    .unwrap();
            assert!(
                output.contains("borrowed-ann") && output.contains("annotation"),
                "{output}"
            );
            assert!(
                output.contains("borrowed-file")
                    && output.contains("content 999")
                    && output.contains("collection=contentId-12345"),
                "{output}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_refuses_a_changed_parent_or_space() {
        let _lock = env_lock();
        for line in ["parent_id: '5'", "status: draft"] {
            let (result, sent) = write_document(&format!("{OWN_PAGE}\n{line}"), false, false).await;
            assert!(result.is_err(), "{line}");
            assert!(sent.is_empty());
        }
        let (result, sent) = write_document(&OWN_PAGE.replace("ENG", "OPS"), false, false).await;
        assert!(result.unwrap_err().to_string().contains("space_key"));
        assert!(sent.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_dry_run_reads_the_page_and_sends_nothing() {
        let _lock = env_lock();
        let (result, sent) = write_document(OWN_PAGE, false, true).await;
        let yaml = result.unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("title: New Title"));
        assert!(sent.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_refuses_a_title_another_page_holds() {
        let _lock = env_lock();
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            // Mounted first, so it answers the title lookup.
            crate::test_support::mount_title_lookup(
                &server,
                "98765",
                serde_json::json!([{"id": "555", "title": "New Title", "status": "current"}]),
            )
            .await;
            mock_page(&server, "12345").await;
            let _env = EnvGuard::set(&server.uri());

            let content =
                format!("---\n{OWN_PAGE}\n---\n\nBody\n").replace("INSTANCE", &server.uri());
            let error =
                run_confluence_write("12345", &content, ContentFormat::Jfm, false, false, dry_run)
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
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_refuses_a_taken_title_and_a_foreign_parent() {
        let _lock = env_lock();
        let doc = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Doc Title\nspace_key: ENG\n---\n\nBody\n";
        // The title is held, or the parent is in another space.
        for (holders, parent) in [
            (
                serde_json::json!([{"id": "555", "title": "Doc Title", "status": "current"}]),
                None,
            ),
            (serde_json::json!([]), Some("11111")),
        ] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", holders).await;
            crate::test_support::mount_parent(&server, "11111", "current", 4242, "OPS").await;
            let _env = EnvGuard::set(&server.uri());

            let mut params = confluence_create_doc_params(doc, None);
            params.dry_run = true;
            params.parent_id = parent.map(String::from);
            let error = run_confluence_create(&params)
                .await
                .unwrap_err()
                .to_string();
            let expected = match parent {
                None => "page 555 is titled",
                Some(_) => "Parent 11111 is in space OPS",
            };
            assert!(error.contains(expected), "{error}");
            assert!(server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| r.method == wiremock::http::Method::GET));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_refuses_a_blog_post_parent_in_a_dry_run_and_a_real_create() {
        let _lock = env_lock();
        let doc = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Doc Title\nspace_key: ENG\n---\n\nBody\n";
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent_of_type(
                &server, "11111", "blogpost", "current", 98765, "ENG",
            )
            .await;
            let _env = EnvGuard::set(&server.uri());

            let mut params = confluence_create_doc_params(doc, None);
            params.dry_run = dry_run;
            params.parent_id = Some("11111".to_string());
            let error = run_confluence_create(&params)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("Parent 11111 is a blog post, which cannot have a page under it"),
                "{error}"
            );
            assert!(server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| r.method == wiremock::http::Method::GET));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_refuses_a_title_too_long_before_a_client_is_made() {
        // Both modes fail before `create_client()`, so no site is needed.
        let long = "x".repeat(256);
        let doc = format!(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: {long}\nspace_key: ENG\n---\n\nBody\n"
        );
        let explicit = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some(long.clone()),
            content: Some("Body".to_string()),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        };
        for mut params in [confluence_create_doc_params(&doc, None), explicit] {
            for dry_run in [false, true] {
                params.dry_run = dry_run;
                let error = run_confluence_create(&params).await.unwrap_err();
                assert!(error.to_string().contains("at most 255"), "{error}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_makes_a_draft_from_a_draft_document() {
        let _lock = env_lock();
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
                serde_json::json!({"status": "draft"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "999"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let doc = "---\ntype: confluence\ntitle: P\nspace_key: ENG\nstatus: draft\n---\n\nBody\n";
        let mut params = confluence_create_doc_params(doc, None);
        let id = run_confluence_create(&params).await.unwrap();
        assert_eq!(id, "999");

        params.dry_run = true;
        let preview = run_confluence_create(&params).await.unwrap();
        assert!(preview.contains("status: draft"), "{preview}");
    }

    // ── Tool handler bodies (direct invocation via Parameters) ────

    use rmcp::handler::server::wrapper::Parameters;

    fn make_server() -> JiraiyaServer {
        JiraiyaServer::new()
    }

    /// Clear env vars so `create_client()` fails cleanly — lets us drive the
    /// tool handler body all the way through the error path.
    fn clear_env() {
        std::env::remove_var(ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(ATLASSIAN_API_TOKEN);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_handler_invalid_format_returns_tool_error() {
        let server = make_server();
        let params = ConfluenceReadParams {
            id: "12345".to_string(),
            format: Some("xml".to_string()),
            version: None,
            rendered: None,
            section: SectionReadParams::default(),
        };
        let result = server.confluence_read(Parameters(params)).await;
        let err = result.unwrap_err();
        assert!(
            err.message.contains("Invalid format"),
            "got: {}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_handler_success_path_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page(&srv, "12345").await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_read(Parameters(ConfluenceReadParams {
                id: "12345".to_string(),
                format: Some("jfm".to_string()),
                version: None,
                rendered: None,
                section: SectionReadParams::default(),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// `confluence_read_to_file` writes the page `confluence_read` would
    /// return and answers with the summary, not the document (#177).
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_to_file_handler_writes_the_page_and_returns_a_summary() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page(&srv, "12345").await;
        let _env = EnvGuard::set(&srv.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("page.md");
        let read = || ConfluenceReadParams {
            id: "12345".to_string(),
            format: None,
            version: None,
            rendered: None,
            section: SectionReadParams::default(),
        };

        let result = make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: read(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();
        let inline = make_server()
            .confluence_read(Parameters(read()))
            .await
            .unwrap();

        let summary = &result.content[0].as_text().unwrap().text;
        assert!(summary.contains("format: jfm"), "{summary}");
        assert!(!summary.contains("Mocked"), "{summary}");
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert_eq!(written, inline.content[0].as_text().unwrap().text);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_to_file_handler_invalid_format_returns_tool_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: ConfluenceReadParams {
                    id: "12345".to_string(),
                    format: Some("xml".to_string()),
                    version: None,
                    rendered: None,
                    section: SectionReadParams::default(),
                },
                output_file: tmp.path().join("page.md").to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Invalid format"), "{}", err.message);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_to_file_handler_refuses_existing_output_file_before_fetching() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("notes.md");
        std::fs::write(&out_path, "keep me").unwrap();

        let err = make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: ConfluenceReadParams {
                    id: "12345".to_string(),
                    format: None,
                    version: None,
                    rendered: None,
                    section: SectionReadParams::default(),
                },
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap_err();

        assert!(
            err.message.contains("Refusing to overwrite"),
            "{}",
            err.message
        );
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "keep me");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_success_path_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "totalSize": 0})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_search(Parameters(ConfluenceSearchParams {
                cql: Some("type = page".to_string()),
                ..ConfluenceSearchParams::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_builds_cql_from_filters() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .and(wiremock::matchers::query_param(
                "cql",
                r#"type = "page" AND space = "ENG" AND title ~ "auth""#,
            ))
            .and(wiremock::matchers::query_param(
                "excerpt",
                "highlight_unescaped",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "totalSize": 0})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_search(Parameters(ConfluenceSearchParams {
                cql: None,
                space: Some("ENG".to_string()),
                title: Some("auth".to_string()),
                excerpt: Some(String::new()),
                ..ConfluenceSearchParams::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_sends_text_type_and_excerpt() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search"))
            .and(wiremock::matchers::query_param(
                "cql",
                r#"type IN ("page", "blogpost") AND text ~ "rollout""#,
            ))
            .and(wiremock::matchers::query_param("excerpt", "none"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "content": {"id": "7", "type": "blogpost", "title": "Rollout"},
                        "url": "/spaces/ENG/blog/7",
                        "lastModified": "2026-11-30T03:07:42.000Z"
                    }],
                    "totalSize": 9,
                    "_links": {"base": "https://example.atlassian.net/wiki"}
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        // The parameters as an MCP client sends them.
        let params: ConfluenceSearchParams = serde_json::from_value(serde_json::json!({
            "text": "rollout",
            "type": ["page", "blogpost"],
            "excerpt": "none"
        }))
        .unwrap();
        let result = make_server()
            .confluence_search(Parameters(params))
            .await
            .unwrap();
        let text = format!("{:?}", result.content);
        assert!(text.contains("type: blogpost"), "{text}");
        assert!(text.contains("total_size: 9"), "{text}");
        assert!(
            text.contains("url: https://example.atlassian.net/wiki/spaces/ENG/blog/7"),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_rejects_an_unknown_excerpt() {
        let _lock = env_lock();
        clear_env();
        let err = make_server()
            .confluence_search(Parameters(ConfluenceSearchParams {
                text: Some("rollout".to_string()),
                excerpt: Some("full".to_string()),
                ..ConfluenceSearchParams::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("Invalid excerpt"), "{}", err.message);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_rejects_cql_with_filters_or_no_input() {
        // Issue #195: `cql` with `space`/`title` must not drop the filters
        // silently. Rejected before any request: no server is configured.
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let cql = || Some("type = page".to_string());
        let cases = [
            (
                ConfluenceSearchParams {
                    cql: cql(),
                    space: Some("ENG".to_string()),
                    ..ConfluenceSearchParams::default()
                },
                "cannot be combined",
            ),
            (
                ConfluenceSearchParams {
                    cql: cql(),
                    title: Some("auth".to_string()),
                    ..ConfluenceSearchParams::default()
                },
                "cannot be combined",
            ),
            (
                ConfluenceSearchParams {
                    cql: cql(),
                    text: Some("auth".to_string()),
                    ..ConfluenceSearchParams::default()
                },
                "cannot be combined",
            ),
            (
                ConfluenceSearchParams {
                    cql: cql(),
                    types: Some(vec!["blogpost".to_string()]),
                    ..ConfluenceSearchParams::default()
                },
                "cannot be combined",
            ),
            (
                ConfluenceSearchParams::default(),
                "Provide a raw `cql` query",
            ),
        ];
        for (params, message) in cases {
            let err = server
                .confluence_search(Parameters(params))
                .await
                .unwrap_err();
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(err.message.contains(message), "{}", err.message);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_user_get_handler_success_path_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "000000000000000000000abc",
                    "accountType": "atlassian",
                    "displayName": "Alice"
                })),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_user_get(Parameters(ConfluenceUserGetParams {
                account_ids: vec!["000000000000000000000abc".to_string()],
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_search_handler_error_path() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_search(Parameters(ConfluenceSearchParams {
                cql: Some("type = page".to_string()),
                limit: Some(5),
                ..ConfluenceSearchParams::default()
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_list_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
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
                        }
                    ]
                })),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_list(Parameters(ConfluenceSpaceListParams {
                keys: None,
                r#type: None,
                status: None,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_list_handler_passes_filter_query_params() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG,DEV"))
            .and(wiremock::matchers::query_param("type", "knowledge_base"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .and(wiremock::matchers::query_param("cursor", "opaque"))
            .and(wiremock::matchers::query_param("limit", "5"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_list(Parameters(ConfluenceSpaceListParams {
                keys: Some(vec!["ENG".to_string(), "DEV".to_string()]),
                r#type: Some("knowledge_base".to_string()),
                status: Some("archived".to_string()),
                cursor: Some("opaque".to_string()),
                limit: Some(5),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// Confluence Cloud returns template-derived space types (e.g. `onboarding`
    /// for the "Software Development" template) that are not in the documented
    /// `global | personal | collaboration | knowledge_base` set. The MCP handler
    /// must pass them through verbatim rather than rejecting client-side.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_list_handler_passes_unrecognised_type_through() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("type", "onboarding"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_list(Parameters(ConfluenceSpaceListParams {
                keys: None,
                r#type: Some("onboarding".to_string()),
                status: None,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_list_handler_maps_api_error_to_tool_error() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_list(Parameters(ConfluenceSpaceListParams {
                keys: None,
                r#type: None,
                status: None,
                cursor: None,
                limit: None,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("500"),
            "expected 500 in mapped tool error, got: {err}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_list_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_space_list(Parameters(ConfluenceSpaceListParams {
                keys: None,
                r#type: None,
                status: None,
                cursor: None,
                limit: None,
            }))
            .await;
        assert!(result.is_err());
    }

    // ── confluence_space_pages handler / fetch_space_pages_yaml ─────

    async fn mock_space_pages_endpoints(
        srv: &wiremock::MockServer,
        space_key: &str,
        space_id: &str,
        results: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", space_key))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": space_id}]})),
            )
            .mount(srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/spaces/{space_id}/pages"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .mount(srv)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_space_pages_yaml_returns_yaml() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_space_pages_endpoints(
            &srv,
            "ENG",
            "98765",
            serde_json::json!([
                {"id": "1", "title": "Home", "status": "current",
                 "authorId": "u1", "createdAt": "2024-01-02T03:04:05Z"}
            ]),
        )
        .await;
        let client = AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let yaml = fetch_space_pages_yaml(&api, "ENG", None, None, None, 25)
            .await
            .unwrap();
        assert!(yaml.contains("Home"));
        assert!(yaml.contains("authorId: u1"));
        assert!(yaml.contains("2024-01-02T03:04:05Z"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_space_pages_yaml_lists_by_key_on_server_dc() {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/space/ENG/content/page"))
            .and(wiremock::matchers::query_param("start", "5"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "type": "page", "status": "current",
                                 "title": "Home", "history": {"latest": true,
                                 "createdBy": {"username": "alice"}}}],
                    "_links": {"next": "/rest/api/space/ENG/content/page?start=6"}
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let client = AtlassianClient::with_auth(
            &srv.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);
        let yaml = fetch_space_pages_yaml(&api, "ENG", None, None, Some("5"), 1)
            .await
            .unwrap();
        assert!(yaml.contains("Home"), "{yaml}");
        assert!(yaml.contains("authorId: alice"), "{yaml}");
        assert!(yaml.contains("next_cursor: \"6\""), "{yaml}");
    }

    /// The delete dry run under a PAT does not send a draft to `draft: true`,
    /// which is refused there.
    #[tokio::test]
    async fn a_server_dc_delete_dry_run_of_a_draft_does_not_name_the_draft_flag() {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/content/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "1", "type": "page", "status": "draft", "title": "D"
                })),
            )
            .mount(&srv)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&srv.uri()));
        let err =
            delete_or_discard_with(&api, ConfluenceContentType::Page, "1", false, false, true)
                .await
                .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("discard it in Confluence itself"), "{err}");
        assert!(!err.contains("--draft"), "{err}");
    }

    /// The user lookup and the watcher dry run under a PAT name users by user
    /// name at the v1 paths.
    #[tokio::test]
    async fn server_dc_users_are_named_by_user_name() {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/user"))
            .and(wiremock::matchers::query_param("username", "jsmith"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "username": "jsmith", "userKey": "k1", "displayName": "Joe Smith"
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/user/watch/space/ENG"))
            .and(wiremock::matchers::query_param("key", "k1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let client = AtlassianClient::with_auth(
            &srv.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let yaml = get_users_yaml(&client, &["jsmith".to_string()])
            .await
            .unwrap();
        assert!(yaml.contains("name: jsmith"), "{yaml}");
        assert!(yaml.contains("key: k1"), "{yaml}");
        assert!(!yaml.contains("account_id"), "{yaml}");

        let yaml = remove_watcher_result(
            &ConfluenceApi::new(client),
            WatchTarget::Space("ENG"),
            Some("key:k1"),
            false,
            true,
        )
        .await
        .unwrap();
        assert!(
            yaml.contains("/rest/api/user/watch/space/ENG?key=k1"),
            "{yaml}"
        );
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn download_attachment_yaml_writes_file_and_reports_metadata() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "mediaType": "image/png",
                    "downloadLink": "/download/attachments/12345/diagram.png"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/diagram.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"PNGDATA".to_vec()))
            .mount(&srv)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.png");
        let client = AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let yaml = download_attachment_yaml(&api, "att-1", Some(out.to_str().unwrap()), false)
            .await
            .unwrap();

        assert!(yaml.contains("id: att-1"));
        assert!(yaml.contains("title: diagram.png"));
        assert!(yaml.contains("media_type: image/png"));
        assert!(yaml.contains("bytes: 7"));
        assert_eq!(std::fs::read(&out).unwrap(), b"PNGDATA");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn download_attachment_yaml_sanitizes_traversal_title() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "../../pwn.txt",
                    "mediaType": "text/plain",
                    "downloadLink": "/download/attachments/12345/pwn.txt"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/pwn.txt",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"EVIL".to_vec()))
            .mount(&srv)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let client = AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let yaml =
            download_attachment_yaml(&api, "att-1", Some(dir.path().to_str().unwrap()), false)
                .await
                .unwrap();

        let sanitized = dir.path().join("pwn.txt");
        assert_eq!(std::fs::read(&sanitized).unwrap(), b"EVIL");
        let result: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(result["path"].as_str(), sanitized.to_str(), "{yaml}");
        assert!(!dir
            .path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("pwn.txt")
            .exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_download_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "mediaType": "image/png",
                    "downloadLink": "/download/attachments/12345/diagram.png"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/diagram.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"PNGDATA".to_vec()))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.png");
        let server = make_server();
        let result = server
            .confluence_attachment_download(Parameters(ConfluenceAttachmentDownloadParams {
                attachment_id: "att-1".to_string(),
                output_path: Some(out.to_string_lossy().into_owned()),
                overwrite: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(std::fs::read(&out).unwrap(), b"PNGDATA");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_download_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_attachment_download(Parameters(ConfluenceAttachmentDownloadParams {
                attachment_id: "att-1".to_string(),
                output_path: None,
                overwrite: None,
            }))
            .await;
        assert!(result.is_err());
    }

    /// Drives the `create_dir_all` branch of `download_attachment_yaml` by
    /// pointing `output_path` at a not-yet-existing nested directory.
    #[tokio::test(flavor = "current_thread")]
    async fn download_attachment_yaml_creates_missing_parent_dirs() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "downloadLink": "/download/attachments/12345/diagram.png"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/diagram.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"PNGDATA".to_vec()))
            .mount(&srv)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("nested").join("sub").join("out.png");
        let client = AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        download_attachment_yaml(&api, "att-1", Some(out.to_str().unwrap()), false)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&out).unwrap(), b"PNGDATA");
    }

    #[test]
    fn resolve_attachment_path_defaults_to_tempdir() {
        let path = resolve_attachment_path(None, "x.txt", "att-1").unwrap();
        assert_eq!(path.file_name().unwrap(), "x.txt");
        assert!(path.parent().unwrap().is_dir());
    }

    #[test]
    fn resolve_attachment_path_existing_dir_joins_title() {
        let dir = tempfile::tempdir().unwrap();
        let path =
            resolve_attachment_path(Some(dir.path().to_str().unwrap()), "x.txt", "att-1").unwrap();
        assert_eq!(path, dir.path().join("x.txt"));
    }

    #[test]
    fn resolve_attachment_path_explicit_file_used_verbatim() {
        let file = std::env::temp_dir().join("foo").join("bar.bin");
        let path = resolve_attachment_path(file.to_str(), "x.txt", "att-1").unwrap();
        assert_eq!(path, file);
    }

    #[test]
    fn resolve_attachment_path_resolves_a_relative_path_against_the_working_directory() {
        let path = resolve_attachment_path(Some("no-such-dir/out.bin"), "x.txt", "att-1").unwrap();
        assert_eq!(
            path,
            std::env::current_dir().unwrap().join("no-such-dir/out.bin")
        );
    }

    #[test]
    fn resolve_attachment_path_expands_a_leading_tilde() {
        let home = crate::test_support::HomeGuard::new();
        let resolve = |path| resolve_attachment_path(Some(path), "x.txt", "att-1").unwrap();
        assert_eq!(resolve("~/out.bin"), home.path().join("out.bin"));
        // `~` alone names the home directory, which exists, so the title is
        // joined to it.
        assert_eq!(resolve("~"), home.path().join("x.txt"));
    }

    #[test]
    fn resolve_attachment_path_names_the_parameter_of_an_invalid_path() {
        let error = resolve_attachment_path(Some(""), "x.txt", "att-1").unwrap_err();
        assert!(error.to_string().contains("Invalid output_path"), "{error}");
    }

    #[test]
    fn resolve_output_dir_creates_a_tilde_path_under_the_home_directory() {
        let home = crate::test_support::HomeGuard::new();
        let path = resolve_output_dir(Some("~/pages".to_string())).unwrap();
        assert_eq!(path, home.path().join("pages"));
        assert!(path.is_dir());
    }

    #[test]
    fn resolve_output_dir_names_the_parameter_of_an_invalid_path() {
        let error = resolve_output_dir(Some(String::new())).unwrap_err();
        assert!(error.to_string().contains("Invalid output_dir"), "{error}");
    }

    /// Mounts attachment `att-1`, `diagram.png`, and its bytes `PNGDATA`.
    async fn mount_diagram_attachment(srv: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "mediaType": "image/png",
                    "downloadLink": "/download/attachments/12345/diagram.png"
                })),
            )
            .mount(srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/diagram.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"PNGDATA".to_vec()))
            .mount(srv)
            .await;
    }

    /// A `~` `output_path` writes under the home directory, reports the
    /// absolute path, and still refuses to replace the file without
    /// `overwrite`.
    #[tokio::test(flavor = "current_thread")]
    async fn download_attachment_yaml_expands_a_tilde_output_path() {
        let home = crate::test_support::HomeGuard::new();
        let srv = wiremock::MockServer::start().await;
        mount_diagram_attachment(&srv).await;
        let api = ConfluenceApi::new(AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap());
        let expected = home.path().join("out.png");

        let yaml = download_attachment_yaml(&api, "att-1", Some("~/out.png"), false)
            .await
            .unwrap();
        let result: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(result["path"].as_str(), expected.to_str());
        assert_eq!(std::fs::read(&expected).unwrap(), b"PNGDATA");

        std::fs::write(&expected, b"mine").unwrap();
        let error = download_attachment_yaml(&api, "att-1", Some("~/out.png"), false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(&expected.display().to_string()),
            "{error}"
        );
        assert_eq!(std::fs::read(&expected).unwrap(), b"mine");

        download_attachment_yaml(&api, "att-1", Some("~/out.png"), true)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&expected).unwrap(), b"PNGDATA");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upload_attachment_result_reads_a_tilde_path_from_the_home_directory() {
        let home = crate::test_support::HomeGuard::new();
        std::fs::write(home.path().join("x.txt"), b"from home").unwrap();
        let srv = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&srv, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .and(wiremock::matchers::body_string_contains("from home"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-1", "title": "x.txt", "version": {"number": 1}}]
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;

        let yaml = upload_attachment_result(
            &phase2d_mock_api(&srv),
            "12345",
            "~/x.txt",
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("att-1"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upload_attachment_result_reports_a_missing_tilde_file_by_its_absolute_path() {
        let home = crate::test_support::HomeGuard::new();
        let srv = wiremock::MockServer::start().await;

        let error = upload_attachment_result(
            &phase2d_mock_api(&srv),
            "12345",
            "~/missing.txt",
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
        let expected = home.path().join("missing.txt");
        assert!(
            error.to_string().contains(&expected.display().to_string()),
            "{error}"
        );
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_and_update_name_the_parameter_of_an_invalid_path() {
        let srv = wiremock::MockServer::start().await;
        let api = phase2d_mock_api(&srv);
        let upload = upload_attachment_result(&api, "12345", "", None, None, false)
            .await
            .unwrap_err();
        let update = update_attachment_result(&api, "12345", "att-1", "", None, None, false)
            .await
            .unwrap_err();
        for error in [upload, update] {
            assert!(error.to_string().contains("Invalid file_path"), "{error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn update_attachment_result_reads_a_tilde_path_from_the_home_directory() {
        let home = crate::test_support::HomeGuard::new();
        std::fs::write(home.path().join("x.txt"), b"new from home").unwrap();
        let srv = wiremock::MockServer::start().await;
        crate::test_support::mount_attachment_on_page(&srv, "att-1", "12345", "x.txt").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .and(wiremock::matchers::body_string_contains("new from home"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "x.txt", "version": {"number": 2}
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;

        let yaml = update_attachment_result(
            &phase2d_mock_api(&srv),
            "12345",
            "att-1",
            "~/x.txt",
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("att-1"), "{yaml}");
    }

    #[test]
    fn resolve_attachment_path_sanitizes_traversal_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = resolve_attachment_path(
            Some(dir.path().to_str().unwrap()),
            "../../evil.txt",
            "att-1",
        )
        .unwrap();
        assert_eq!(path, dir.path().join("evil.txt"));
    }

    #[test]
    fn resolve_attachment_path_tempdir_sanitizes_absolute_title() {
        let path = resolve_attachment_path(None, "/etc/passwd", "att-1").unwrap();
        assert_eq!(path.file_name().unwrap(), "passwd");
        assert!(path.parent().unwrap().is_dir());
    }

    /// Covers the Err branch of `resolve_space_id` inside
    /// `fetch_space_pages_yaml` — the happy-path test above only exercises
    /// the success branch of the `?` on the resolve call.
    #[tokio::test(flavor = "current_thread")]
    async fn fetch_space_pages_yaml_propagates_resolve_space_id_error() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        let client = AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = fetch_space_pages_yaml(&api, "NOPE", None, None, None, 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_pages_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_space_pages_endpoints(
            &srv,
            "ENG",
            "100",
            serde_json::json!([
                {"id": "1", "title": "Home", "status": "current",
                 "parentId": null, "authorId": "u1",
                 "createdAt": "2024-01-02T03:04:05Z"}
            ]),
        )
        .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_pages(Parameters(ConfluenceSpacePagesParams {
                space: "ENG".to_string(),
                status: None,
                sort: None,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_pages_handler_passes_filter_query_params() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "55"}]})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/55/pages"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .and(wiremock::matchers::query_param("sort", "-created-date"))
            .and(wiremock::matchers::query_param("cursor", "opaque"))
            .and(wiremock::matchers::query_param("limit", "5"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_pages(Parameters(ConfluenceSpacePagesParams {
                space: "ENG".to_string(),
                status: Some("archived".to_string()),
                sort: Some("-created-date".to_string()),
                cursor: Some("opaque".to_string()),
                limit: Some(5),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_pages_handler_maps_api_error_to_tool_error() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "1"}]})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/1/pages"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_space_pages(Parameters(ConfluenceSpacePagesParams {
                space: "ENG".to_string(),
                status: None,
                sort: None,
                cursor: None,
                limit: None,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("500"),
            "expected 500 in mapped tool error, got: {err}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_pages_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_space_pages(Parameters(ConfluenceSpacePagesParams {
                space: "ENG".to_string(),
                status: None,
                sort: None,
                cursor: None,
                limit: None,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_handler_invalid_format_returns_tool_error() {
        let server = make_server();
        let result = server
            .confluence_create(Parameters(
                ConfluenceCreateParams {
                    content_path: None,
                    document_path: None,
                    document: None,
                    space_key: Some("ENG".to_string()),
                    title: Some("T".to_string()),
                    content: Some("body".to_string()),
                    parent_id: None,
                    format: Some("xml".to_string()),
                    unlink_media: false,
                    dry_run: false,
                }
                .into(),
            ))
            .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("Invalid format"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_create(Parameters(
                ConfluenceCreateParams {
                    content_path: None,
                    document_path: None,
                    document: None,
                    space_key: Some("ENG".to_string()),
                    title: Some("T".to_string()),
                    content: Some("body".to_string()),
                    parent_id: None,
                    format: None,
                    unlink_media: false,
                    dry_run: false,
                }
                .into(),
            ))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_handler_refuses_an_unknown_frontmatter_key_before_any_request() {
        // Issue #264: `parent:` for `parent_id:` made the page at the space
        // root. A dry run is refused the same way.
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let doc = "---\ntype: confluence\ntitle: Child\nspace_key: ENG\nparent: 42\n---\n\nBody\n";
        for dry_run in [false, true] {
            let err = make_server()
                .confluence_create(Parameters(
                    ConfluenceCreateParams {
                        dry_run,
                        ..confluence_create_doc_params(doc, None)
                    }
                    .into(),
                ))
                .await
                .unwrap_err();
            assert!(
                err.message.contains(
                    "Unknown Confluence frontmatter key(s): parent (did you mean `parent_id`?)"
                ),
                "dry_run={dry_run}: {err:?}"
            );
        }
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_create_handler_success_path_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&srv)
            .await;
        crate::test_support::mount_title_lookup(&srv, "98765", serde_json::json!([])).await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_create(Parameters(
                ConfluenceCreateParams {
                    content_path: None,
                    document_path: None,
                    document: None,
                    space_key: Some("ENG".to_string()),
                    title: Some("T".to_string()),
                    content: Some("Body".to_string()),
                    parent_id: None,
                    format: None,
                    unlink_media: false,
                    dry_run: false,
                }
                .into(),
            ))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_success_path_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Old",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: Some("New body".to_string()),
                content_path: None,
                format: None,
                upload_images: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_reads_content_from_path() {
        // Issue #1093: the body may be supplied via `content_path` (read from
        // disk by the server) instead of inline `content`.
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Old",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("body.md");
        std::fs::write(&path, "New body from disk").unwrap();

        let server = make_server();
        let result = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: None,
                content_path: Some(path.to_str().unwrap().to_string()),
                format: None,
                upload_images: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// Page `12345` at version 3 with an empty body, accepting updates.
    /// Credentials point at it while the guard lives.
    async fn mock_empty_page() -> (wiremock::MockServer, EnvGuard) {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Old",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let env = EnvGuard::set(&srv.uri());
        (srv, env)
    }

    /// An inline file and an image whose attachments Confluence cannot find,
    /// as `confluence_read` shows them once the attachments are in the trash.
    const UNKNOWN_MEDIA: [&str; 2] = [
        "See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} here.",
        "![](){type=file id=UNKNOWN_MEDIA_ID collection=}",
    ];

    fn media_write(content: &str, unlink_media: bool, dry_run: bool) -> ConfluenceWriteParams {
        ConfluenceWriteParams {
            expected_version: None,
            version_message: None,
            allow_mismatch: false,
            ignore_version: false,
            detach_comments: false,
            unlink_media,
            allow_unchanged: false,
            overwrite_editor_draft: false,
            dry_run,
            id: "12345".to_string(),
            content: Some(content.to_string()),
            content_path: None,
            format: None,
            upload_images: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_refuses_media_confluence_cannot_find_before_any_request() {
        // Issue rust-works/jiraiya#483: the write stored each as
        // `UNKNOWN_ATTACHMENT` and said nothing.
        let _lock = env_lock();
        for content in UNKNOWN_MEDIA {
            for dry_run in [false, true] {
                let (srv, _env) = mock_empty_page().await;
                let err = make_server()
                    .confluence_write(Parameters(media_write(content, false, dry_run)))
                    .await
                    .unwrap_err();
                assert!(
                    err.message
                        .starts_with("Refusing to write page 12345: its body holds an "),
                    "{}",
                    err.message
                );
                assert!(
                    err.message
                        .ends_with("To unlink it anyway, set `unlink_media: true`"),
                    "{}",
                    err.message
                );
                let received = srv.received_requests().await.unwrap();
                assert!(!received.is_empty());
                assert!(
                    received
                        .iter()
                        .all(|r| r.method == wiremock::http::Method::GET
                            && r.url.query() != Some("body-format=storage")),
                    "{received:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_rebuilds_unresolved_media_from_storage_and_skips_unchanged() {
        let _lock = env_lock();
        let stored_adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "See "},
                    {"type": "mediaInline", "attrs": {
                        "id": "UNKNOWN_MEDIA_ID", "collection": "", "__fileName": "cross.txt"
                    }},
                    {"type": "text", "text": " here."}
                ]},
                {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {
                        "type": "file", "id": "UNKNOWN_MEDIA_ID", "collection": ""
                    }}
                ]}
            ]
        });
        let storage_xml = concat!(
            "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"cross.txt\"><ri:page ri:content-title=\"Specs\" /></ri:attachment>",
            "</ac:parameter></ac:structured-macro> here.</p>",
            "<ac:image><ri:attachment ri:filename=\"diagram.png\" /></ac:image>",
        );

        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Old", "status": "current", "spaceId": "98765",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {"value": stored_adf.to_string()}}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Old", "status": "current", "spaceId": "98765",
                    "version": {"number": 3},
                    "body": {"storage": {"representation": "storage", "value": storage_xml}}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/storage",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"asyncId": "mcp-conv"})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/contentbody/convert/async/mcp-conv",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "COMPLETED",
                "representation": "storage",
                "value": concat!(
                    "<p>Edited.</p>",
                    "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
                    "<ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" />",
                    "</ac:parameter></ac:structured-macro> here.</p>",
                    "<ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>",
                )
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "12345", "version": {"number": 4}})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        // Unchanged write skips cleanly.
        let unchanged = UNKNOWN_MEDIA.join("\n\n");
        let skipped = make_server()
            .confluence_write(Parameters(media_write(&unchanged, false, false)))
            .await
            .unwrap();
        assert!(
            result_text(&skipped).starts_with("No changes detected:"),
            "{skipped:?}"
        );

        // Edited dry-run previews `representation: "storage"` + `rebuilt_attachments` with 0 POST/PUT.
        let edited = format!("Edited.\n\n{unchanged}");
        let dry = make_server()
            .confluence_write(Parameters(media_write(&edited, false, true)))
            .await
            .unwrap();
        let (preview, warnings) = parse_with_warnings(&result_text(&dry));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(preview["body"]["body"]["representation"], "storage");
        assert_eq!(
            preview["body"]["body"]["rebuilt_attachments"]
                .as_sequence()
                .unwrap()
                .len(),
            2
        );
        assert!(!srv
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method != wiremock::http::Method::GET));

        // Edited write sends `representation: "storage"` with spliced `<ri:attachment>`s.
        let written = make_server()
            .confluence_write(Parameters(media_write(&edited, false, false)))
            .await
            .unwrap();
        assert_eq!(result_text(&written), "Updated 12345 (version 4)");
        let puts: Vec<serde_json::Value> = srv
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0]["body"]["representation"], "storage");
        let storage_sent = puts[0]["body"]["value"].as_str().unwrap();
        assert!(storage_sent.contains(
            "<ri:attachment ri:filename=\"cross.txt\"><ri:page ri:content-title=\"Specs\" /></ri:attachment>"
        ));
        assert!(storage_sent.contains("<ri:attachment ri:filename=\"diagram.png\" />"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_unlinks_media_when_asked_and_says_so() {
        let _lock = env_lock();
        let content = UNKNOWN_MEDIA.join("\n\n");
        for dry_run in [false, true] {
            let (srv, _env) = mock_empty_page().await;
            let result = make_server()
                .confluence_write(Parameters(media_write(&content, true, dry_run)))
                .await
                .unwrap();
            let text = &result.content[0].as_text().unwrap().text;
            let warning = "2 media (an inline file and an image) whose attachment Confluence \
                           cannot find are stored as `UNKNOWN_ATTACHMENT`, unlinking them for good";
            let puts: Vec<serde_json::Value> = srv
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == wiremock::http::Method::PUT)
                .map(|r| r.body_json().unwrap())
                .collect();
            if dry_run {
                let (preview, warnings) = parse_with_warnings(text);
                assert_eq!(warnings, [warning], "{text}");
                assert_eq!(preview["method"].as_str(), Some("PUT"), "{text}");
                assert!(puts.is_empty());
            } else {
                assert!(text.starts_with(&format!("warning: {warning}")), "{text}");
                let body: serde_json::Value =
                    serde_json::from_str(puts[0]["body"]["value"].as_str().unwrap()).unwrap();
                assert_eq!(body["content"][0]["content"][1]["type"], "mediaInline");
                assert_eq!(
                    body["content"][0]["content"][1]["attrs"]["id"],
                    "UNKNOWN_MEDIA_ID"
                );
                assert_eq!(body["content"][1]["type"], "mediaSingle");
                assert_eq!(
                    body["content"][1]["content"][0]["attrs"]["id"],
                    "UNKNOWN_MEDIA_ID"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_dry_run_without_credentials_warns_of_unlinked_media() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let result = make_server()
            .confluence_write(Parameters(media_write(UNKNOWN_MEDIA[1], true, true)))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        let (_, warnings) = parse_with_warnings(text);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("an image whose attachment Confluence cannot find")),
            "{text}"
        );
    }

    /// Page `12345` titled "Old" at version 3, holding "Same body" with
    /// Confluence's `null` for the paragraph's `localId`, and accepting
    /// updates. Credentials point at it while the guard lives.
    async fn mock_unchanged_page() -> (wiremock::MockServer, EnvGuard) {
        mock_unchanged_page_holding(serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "attrs": {"localId": null},
             "content": [{"type": "text", "text": "Same body"}]}]}))
        .await
    }

    /// [`mock_unchanged_page`], holding the ADF `body`.
    async fn mock_unchanged_page_holding(
        body: serde_json::Value,
    ) -> (wiremock::MockServer, EnvGuard) {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Old",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let env = EnvGuard::set(&srv.uri());
        (srv, env)
    }

    fn unchanged_write(allow_unchanged: bool, dry_run: bool) -> ConfluenceWriteParams {
        ConfluenceWriteParams {
            expected_version: None,
            version_message: None,
            allow_mismatch: false,
            ignore_version: false,
            detach_comments: false,
            unlink_media: false,
            allow_unchanged,
            overwrite_editor_draft: false,
            dry_run,
            id: "12345".to_string(),
            content: Some(
                "---\ntype: confluence\npage_id: '12345'\ntitle: Old\nversion: 3\n---\n\n\
                 Same body\n"
                    .to_string(),
            ),
            content_path: None,
            format: None,
            upload_images: false,
        }
    }

    /// The result of a write skipped as unchanged: a report, or on a dry run
    /// the same report in a YAML document under its verdict.
    fn assert_skipped_as_unchanged(text: &str, dry_run: bool) {
        const REPORT: &str = "No changes detected: page 12345 already has this title and body, \
                              so nothing was written. To send it anyway, set \
                              `allow_unchanged: true`";
        if dry_run {
            let yaml: serde_norway::Value = serde_norway::from_str(text).unwrap();
            assert_eq!(yaml["outcome"], "no changes");
            assert_eq!(yaml["changed"], false);
            assert_eq!(yaml["detail"], REPORT);
        } else {
            assert_eq!(text, REPORT);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_skipped_dry_runs_warnings_are_keys_of_its_yaml() {
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        let mut params = unchanged_write(false, true);
        params.content = params
            .content
            .map(|doc| doc.replace("title: Old", "title: ''"));

        let result = make_server()
            .confluence_write(Parameters(params))
            .await
            .unwrap();

        let text = result_text(&result);
        let yaml: serde_norway::Value = serde_norway::from_str(&text).unwrap();
        assert_eq!(yaml["outcome"], "no changes", "{text}");
        assert!(yaml["warnings"][0].as_str().is_some(), "{text}");
        assert!(sent_beyond_reads(&srv).await.is_empty());
    }

    /// An upload's preflight is a dry run of the write, but a write that was
    /// not asked for as one does not fail with a dry run's verdict.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn only_a_dry_runs_invalid_adf_error_opens_with_a_verdict() {
        use crate::test_support::image_upload;

        let server = image_upload::confluence().await;
        let invalid =
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::\n\n![s](shot.png)\n";
        let (_dir, file) = image_upload::body_file(invalid);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let tools = JiraiyaServer::new();

        for dry_run in [false, true] {
            let params = serde_json::json!({
                "id": "12345", "content_path": file, "upload_images": true, "dry_run": dry_run
            });
            let err = tools
                .confluence_write(Parameters(serde_json::from_value(params).unwrap()))
                .await
                .unwrap_err()
                .message;
            assert!(err.contains("invalid ADF nesting"), "{err}");
            assert_eq!(err.starts_with(INVALID_VERDICT), dry_run, "{err}");
        }
    }

    /// `confluence_blog_write` opens its dry run with the verdict too.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn a_blog_write_dry_run_gives_an_outcome() {
        use crate::test_support::image_upload;

        let server = image_upload::confluence().await;
        image_upload::add_blog_post(&server).await;
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let params = serde_json::json!({"id": "777", "content": "New.", "dry_run": true});

        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(serde_json::from_value(params).unwrap()))
            .await
            .unwrap();

        let text = result_text(&result);
        let yaml: serde_norway::Value = serde_norway::from_str(&text).unwrap();
        assert_eq!(yaml["outcome"], "would update v3 -> v4", "{text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_of_the_pages_own_title_and_body_sends_nothing() {
        // Issue #487.
        let _lock = env_lock();
        for dry_run in [false, true] {
            let (srv, _env) = mock_unchanged_page().await;
            let result = make_server()
                .confluence_write(Parameters(unchanged_write(false, dry_run)))
                .await
                .unwrap();
            assert_skipped_as_unchanged(&result_text(&result), dry_run);
            assert!(sent_beyond_reads(&srv).await.is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_reports_the_version_confluence_kept() {
        // Issue rust-works/jiraiya#596.
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        crate::test_support::mount_kept_version(&srv, "pages", "12345", 3).await;
        let result = make_server()
            .confluence_write(Parameters(unchanged_write(true, false)))
            .await
            .unwrap();
        assert_eq!(
            result_text(&result),
            "Confluence accepted the update of page 12345 but made no new version: it is still \
             at version 3"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_reports_the_version_confluence_made() {
        // Issue rust-works/jiraiya#999: sent as version 4, over version 3.
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        crate::test_support::mount_kept_version(&srv, "pages", "12345", 4).await;
        let result = make_server()
            .confluence_write(Parameters(unchanged_write(true, false)))
            .await
            .unwrap();
        assert_eq!(result_text(&result), "Updated 12345 (version 4)");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_with_allow_unchanged_writes_a_new_version() {
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        let result = make_server()
            .confluence_write(Parameters(unchanged_write(true, false)))
            .await
            .unwrap();
        assert_eq!(result_text(&result), "Updated 12345");
        let sent = srv.received_requests().await.unwrap();
        let put = sent
            .iter()
            .find(|r| r.method == wiremock::http::Method::PUT)
            .unwrap();
        let body: serde_json::Value = put.body_json().unwrap();
        assert_eq!(body["version"]["number"], 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_warns_about_an_unchanged_document_it_does_not_write() {
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        let mut params = unchanged_write(false, false);
        params.content = params.content.map(|content| {
            // Without a `page_id`, another site is only worth a warning.
            content.replace(
                "page_id: '12345'\n",
                "instance: https://other.example.net\n",
            )
        });
        let result = make_server()
            .confluence_write(Parameters(params))
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(
            text.contains("the document's `instance` is https://other.example.net"),
            "{text}"
        );
        assert!(text.ends_with("set `allow_unchanged: true`"), "{text}");
        assert!(sent_beyond_reads(&srv).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_says_nothing_of_unlinking_media_it_does_not_write() {
        // Issue rust-works/jiraiya#808: it warned that the media was being
        // unlinked for good, and then that nothing was written.
        let _lock = env_lock();
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"id": "UNKNOWN_MEDIA_ID", "collection": ""}}]}]});
        let params = |allow_unchanged: bool, dry_run: bool| ConfluenceWriteParams {
            content: Some(body.to_string()),
            format: Some("adf".to_string()),
            unlink_media: true,
            ..unchanged_write(allow_unchanged, dry_run)
        };
        for dry_run in [false, true] {
            let (srv, _env) = mock_unchanged_page_holding(body.clone()).await;
            let result = make_server()
                .confluence_write(Parameters(params(false, dry_run)))
                .await
                .unwrap();
            assert_skipped_as_unchanged(&result_text(&result), dry_run);
            assert!(sent_beyond_reads(&srv).await.is_empty());

            // Sent regardless, the write warns as any other does.
            let result = make_server()
                .confluence_write(Parameters(params(true, dry_run)))
                .await
                .unwrap();
            let text = result_text(&result);
            assert!(
                text.contains(
                    "an inline file whose attachment Confluence cannot find is stored as \
                     `UNKNOWN_ATTACHMENT`, unlinking it for good"
                ),
                "{text}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_omits_write_only_warnings_when_skipped_as_unchanged() {
        // Issue rust-works/jiraiya#815: a skipped unchanged write must not warn
        // that it is overwriting a newer version or applying a mismatched
        // document, while `allow_unchanged: true` still warns as usual.
        let _lock = env_lock();
        let cases = [
            (
                "version: 3",
                "version: 1",
                true,
                false,
                "overwriting version 3 of page 12345 with a document based on version 1",
            ),
            (
                "page_id: '12345'",
                "page_id: '999'",
                false,
                true,
                "writing a document that does not describe page 12345",
            ),
        ];
        for (from, to, ignore_version, allow_mismatch, expected_warning) in cases {
            for dry_run in [false, true] {
                let (srv, _env) = mock_unchanged_page().await;
                let base = unchanged_write(false, dry_run);
                let doc = base.content.clone().unwrap().replace(from, to);
                let params = |allow_unchanged: bool| ConfluenceWriteParams {
                    content: Some(doc.clone()),
                    ignore_version,
                    allow_mismatch,
                    allow_unchanged,
                    ..unchanged_write(allow_unchanged, dry_run)
                };

                let skipped = make_server()
                    .confluence_write(Parameters(params(false)))
                    .await
                    .unwrap();
                assert_skipped_as_unchanged(&result_text(&skipped), dry_run);
                assert!(sent_beyond_reads(&srv).await.is_empty());

                let sent = make_server()
                    .confluence_write(Parameters(params(true)))
                    .await
                    .unwrap();
                let text = result_text(&sent);
                assert!(text.contains(expected_warning), "{text}");
            }
        }
    }

    /// Page `12345` at version 3, whose body anchors open inline comment 101
    /// to "rollout plan", accepting updates. Credentials point at it while
    /// the guard lives.
    async fn mock_commented_page() -> (wiremock::MockServer, EnvGuard) {
        let srv = wiremock::MockServer::start().await;
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "The "},
                {"type": "text", "text": "rollout plan", "marks": [{"type": "annotation",
                    "attrs": {"id": "a", "annotationType": "inlineComment"}}]}]}]});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Old",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/inline-comments"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "101",
                    "resolutionStatus": "open",
                    "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                    "properties": {"inlineMarkerRef": "a", "inlineOriginalSelection": "rollout plan"}
                }]
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let env = EnvGuard::set(&srv.uri());
        (srv, env)
    }

    fn commented_write(detach_comments: bool, dry_run: bool) -> ConfluenceWriteParams {
        ConfluenceWriteParams {
            expected_version: None,
            version_message: None,
            allow_mismatch: false,
            ignore_version: false,
            detach_comments,
            unlink_media: false,
            allow_unchanged: false,
            overwrite_editor_draft: false,
            dry_run,
            id: "12345".to_string(),
            content: Some("The rollout plan, rewritten".to_string()),
            content_path: None,
            format: None,
            upload_images: false,
        }
    }

    /// The methods and paths `srv` received, other than reads of the page and
    /// its space.
    async fn sent_beyond_reads(srv: &wiremock::MockServer) -> Vec<String> {
        srv.received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .filter(|r| r != "GET /wiki/api/v2/pages/12345" && !r.contains("/spaces/"))
            .collect()
    }

    /// [`mock_commented_page`], whose draft in the Confluence editor holds an
    /// unpublished paragraph.
    async fn mock_edited_page() -> (wiremock::MockServer, EnvGuard) {
        let (srv, env) = mock_commented_page().await;
        crate::test_support::mount_editor_draft(
            &srv,
            "pages",
            "12345",
            "Old",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        (srv, env)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_refuses_unpublished_editor_changes_unless_asked() {
        // Issue #485.
        let _lock = env_lock();
        for dry_run in [false, true] {
            let (srv, _env) = mock_edited_page().await;
            let err = make_server()
                .confluence_write(Parameters(commented_write(true, dry_run)))
                .await
                .unwrap_err();
            assert!(
                err.message.starts_with(
                    "Refusing to write page 12345: its draft in the Confluence editor differs"
                ),
                "dry run {dry_run}: {err:?}"
            );
            assert!(
                err.message
                    .ends_with("To write it anyway, set `overwrite_editor_draft: true`"),
                "{err:?}"
            );
            assert!(crate::test_support::put_bodies(&srv).await.is_empty());

            let mut params = commented_write(true, dry_run);
            params.overwrite_editor_draft = true;
            let result = make_server()
                .confluence_write(Parameters(params))
                .await
                .unwrap();
            let text = &result.content[0].as_text().unwrap().text;
            assert!(
                text.contains("the draft of page 12345 in the Confluence editor differs"),
                "dry run {dry_run}: {text}"
            );
            assert_eq!(
                crate::test_support::put_bodies(&srv).await.len(),
                usize::from(!dry_run)
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_keeps_a_highlight_added_since_the_read() {
        // rust-works/jiraiya#1016: the dry run says what the write does.
        let _lock = env_lock();
        for dry_run in [false, true] {
            let (srv, _env) = mock_commented_page().await;
            crate::test_support::mount_title_lookup(&srv, "98765", serde_json::json!([])).await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"id": "12345", "version": {"number": 4}}),
                    ),
                )
                .mount(&srv)
                .await;
            let mut params = commented_write(false, dry_run);
            params.content = Some(
                "---\ntype: confluence\npage_id: '12345'\ntitle: New\ncomment_markers: []\n\
                 ---\n\nThe rollout plan\n"
                    .to_string(),
            );
            let result = make_server()
                .confluence_write(Parameters(params))
                .await
                .unwrap();
            let text = format!("{result:?}");
            assert!(
                text.contains("keeping 1 inline-comment highlight"),
                "{text}"
            );
            let puts = crate::test_support::put_bodies(&srv).await;
            assert_eq!(puts.len(), usize::from(!dry_run), "{puts:?}");
            assert!(puts
                .iter()
                .all(|put| put.to_string().contains("annotation")));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_refuses_to_detach_an_open_comment() {
        // Issue #194: the write detached the comment and said nothing.
        let _lock = env_lock();
        for dry_run in [false, true] {
            let (srv, _env) = mock_commented_page().await;
            let err = make_server()
                .confluence_write(Parameters(commented_write(false, dry_run)))
                .await
                .unwrap_err();
            assert!(
                err.message.contains(
                    "Refusing to write page 12345: the new body drops the highlight of 1 open \
                     inline comment (comment 101 on \"rollout plan\")"
                ),
                "{}",
                err.message
            );
            assert!(
                err.message
                    .contains("To detach it anyway, set `detach_comments: true`"),
                "{}",
                err.message
            );
            assert_eq!(
                sent_beyond_reads(&srv).await,
                ["GET /wiki/api/v2/pages/12345/inline-comments"]
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_detaches_comments_when_asked_and_says_so() {
        let _lock = env_lock();
        for dry_run in [false, true] {
            let (srv, _env) = mock_commented_page().await;
            let result = make_server()
                .confluence_write(Parameters(commented_write(true, dry_run)))
                .await
                .unwrap();
            assert!(!result.is_error.unwrap_or(false));
            let text = &result.content[0].as_text().unwrap().text;
            let warning = "detaching 1 open inline comment from the text of page 12345 \
                           (comment 101 on \"rollout plan\")";
            if dry_run {
                // Issue #340: the preview stays one YAML document.
                let (preview, warnings) = parse_with_warnings(text);
                assert_eq!(warnings.len(), 1, "{text}");
                assert!(warnings[0].starts_with(warning), "{text}");
                assert_eq!(preview["method"].as_str(), Some("PUT"), "{text}");
            } else {
                assert!(text.starts_with(&format!("warning: {warning}")), "{text}");
            }
            let mut expected = vec!["GET /wiki/api/v2/pages/12345/inline-comments"];
            if !dry_run {
                expected.push("PUT /wiki/api/v2/pages/12345");
            }
            assert_eq!(sent_beyond_reads(&srv).await, expected, "dry run {dry_run}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_dry_run_lists_the_plans_warnings_in_one_yaml_document() {
        // Issue #340: the write plan's warnings and the detached comment each
        // made a `warning:` line in front of the preview.
        let _lock = env_lock();
        let (_srv, _env) = mock_commented_page().await;
        let mut params = commented_write(true, true);
        params.content = Some("The plan: [it's \"#1\"](tel:+1555)".to_string());
        let result = make_server()
            .confluence_write(Parameters(params))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        let (preview, warnings) = parse_with_warnings(text);
        assert_eq!(warnings.len(), 2, "{text}");
        assert!(
            warnings[0].contains("the link \"it's \"#1\"\" as `#`"),
            "{text}"
        );
        assert!(
            warnings[1].starts_with("detaching 1 open inline comment"),
            "{text}"
        );
        assert_eq!(preview["method"].as_str(), Some("PUT"), "{text}");
        assert_eq!(
            preview["body"]["version"]["number"].as_u64(),
            Some(4),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_content_and_path_conflict_errors() {
        // Both sources supplied → mutually-exclusive error, before any HTTP.
        let server = make_server();
        let err = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: Some("inline".to_string()),
                content_path: Some("/tmp/whatever.md".to_string()),
                format: None,
                upload_images: false,
            }))
            .await
            .unwrap_err();
        assert!(err
            .message
            .contains("Provide either `content` or `content_path`, not both"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_requires_content_or_path() {
        // Neither source supplied → required-body error, before any HTTP.
        let server = make_server();
        let err = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: None,
                content_path: None,
                format: None,
                upload_images: false,
            }))
            .await
            .unwrap_err();
        assert!(err
            .message
            .contains("Provide either `content` or `content_path`."));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_invalid_format_returns_tool_error() {
        let server = make_server();
        let result = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: Some("body".to_string()),
                content_path: None,
                format: Some("xml".to_string()),
                upload_images: false,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("Invalid format"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_write(Parameters(ConfluenceWriteParams {
                expected_version: None,
                version_message: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                dry_run: false,
                id: "12345".to_string(),
                content: Some("body".to_string()),
                content_path: None,
                format: None,
                upload_images: false,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_delete_handler_success_message() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        crate::test_support::mount_page_status(&srv, "12345", "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "12345".to_string(),
                confirm: true,
                purge: None,
                draft: None,
                dry_run: false,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_delete_handler_without_confirm_returns_tool_error() {
        let server = make_server();
        let result = server
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "12345".to_string(),
                confirm: false,
                purge: None,
                draft: None,
                dry_run: false,
                ..Default::default()
            }))
            .await;
        assert!(result.is_err());
    }

    // ── parse_move_position ────────────────────────────────────────

    #[test]
    fn parse_move_position_default_is_append() {
        assert!(matches!(
            parse_move_position(None).unwrap(),
            MovePosition::Append
        ));
    }

    #[test]
    fn parse_move_position_case_insensitive() {
        assert!(matches!(
            parse_move_position(Some("APPEND")).unwrap(),
            MovePosition::Append
        ));
        assert!(matches!(
            parse_move_position(Some("Before")).unwrap(),
            MovePosition::Before
        ));
        assert!(matches!(
            parse_move_position(Some("after")).unwrap(),
            MovePosition::After
        ));
    }

    #[test]
    fn parse_move_position_invalid_errors() {
        let err = parse_move_position(Some("sideways")).unwrap_err();
        assert!(err.to_string().contains("Invalid position"));
    }

    // ── confluence_move handler ────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_invalid_position_returns_tool_error() {
        let server = make_server();
        let result = server
            .confluence_move(Parameters(ConfluenceMoveParams {
                page_id: "12345".to_string(),
                target_id: "456".to_string(),
                position: Some("sideways".to_string()),
                allow_cross_space: false,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("Invalid position"));
    }

    /// Mounts a move of page 12345 under 456 that takes it from space
    /// `page_space` to `target_space`, expecting `moves` move requests.
    async fn mount_confluence_move(
        srv: &wiremock::MockServer,
        page_space: &str,
        target_space: &str,
        moves: u64,
    ) {
        let space = |id: &str, key: &str| {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/rest/api/content/{id}"
                )))
                .and(wiremock::matchers::query_param("expand", "space"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": id, "space": {"key": key}})),
                )
        };
        // The page is in `page_space` until it has moved.
        space("12345", page_space).up_to_n_times(1).mount(srv).await;
        space("12345", target_space).mount(srv).await;
        space("456", target_space).mount(srv).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .expect(moves)
            .mount(srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Moved Page",
                    "status": "current",
                    "spaceId": "98765",
                    "parentId": "456"
                })),
            )
            .mount(srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "456"}]})),
            )
            .expect(moves)
            .mount(srv)
            .await;
    }

    fn move_params(allow_cross_space: bool) -> ConfluenceMoveParams {
        ConfluenceMoveParams {
            page_id: "12345".to_string(),
            target_id: "456".to_string(),
            position: None,
            allow_cross_space,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_confluence_move(&srv, "ENG", "ENG", 1).await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_move(Parameters(move_params(false)))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(text.contains("space_key: ENG\n"), "{text}");
        assert!(!text.contains("previous_space_key"), "{text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_refuses_another_space_by_default() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_confluence_move(&srv, "ENG", "OPS", 0).await;
        let _env = EnvGuard::set(&srv.uri());

        let err = make_server()
            .confluence_move(Parameters(move_params(false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("Nothing was moved"), "{}", err.message);
        assert!(
            err.message.contains("set `allow_cross_space: true`"),
            "{}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_moves_to_another_space_when_allowed() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_confluence_move(&srv, "ENG", "OPS", 1).await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_move(Parameters(move_params(true)))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(
            text.contains("space_key: OPS\nprevious_space_key: ENG\n"),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_reads_a_folder_back_as_a_folder() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        // Folder 12345 is read from the v2 folder endpoint; page 456, which v2
        // does not answer here, from v1.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/456"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "456", "type": "page", "status": "current",
                    "space": {"key": "ENG"}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "98", "key": "ENG"})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/folders/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "status": "current", "spaceId": "98", "title": "Plans", "parentId": "456", "parentType": "page"
                })),
            )
            .expect(3)
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/folders/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "456", "type": "page"}]})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_move(Parameters(move_params(false)))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert_eq!(
            text,
            "---\nid: \"12345\"\ntitle: Plans\nspace_key: ENG\nparent_id: \"456\"\n\
             ancestors:\n  - \"456\""
        );
        let requests = srv.received_requests().await.unwrap();
        // A folder is not read back as a page, and needs no v1 read.
        assert!(requests.iter().all(|request| {
            let path = request.url.path();
            path != "/wiki/api/v2/pages/12345/ancestors" && path != "/wiki/rest/api/content/12345"
        }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_move_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_move(Parameters(ConfluenceMoveParams {
                page_id: "12345".to_string(),
                target_id: "456".to_string(),
                position: Some("append".to_string()),
                allow_cross_space: false,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_handler_missing_id_and_space_returns_tool_error() {
        let server = make_server();
        let result = server
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: None,
                blog: false,
                space: None,
                output_dir: None,
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("`id` or `space`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Root",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let tmp = tempfile::tempdir().unwrap();
        let server = make_server();
        let result = server
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: Some(tmp.path().to_string_lossy().to_string()),
                title_filter: None,
                concurrency: Some(1),
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_of_html_exports_the_rendered_page() {
        use crate::atlassian::confluence_types::ConfluenceContentType;
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        crate::test_support::mount_rendered(
            &srv,
            ConfluenceContentType::Page,
            None,
            "<p>shown</p>",
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        // The listing's own read of the page takes the rendered one's answer.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Rendered Page", "status": "current", "spaceId": "98"
                })),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let tmp = tempfile::tempdir().unwrap();
        let result = make_server()
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: Some(tmp.path().to_string_lossy().to_string()),
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: Some("HTML".to_string()),
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap();

        let yaml = format!("{:?}", result.content);
        assert!(yaml.contains("contents: "), "{yaml}");
        let page =
            std::fs::read_to_string(tmp.path().join("12345-rendered-page/index.html")).unwrap();
        assert!(page.contains("<p>shown</p>"), "{page}");
    }

    #[test]
    fn the_download_format_takes_html_as_well() {
        for (raw, format) in [
            (None, DownloadFormat::Jfm),
            (Some("ADF"), DownloadFormat::Adf),
            (Some("html"), DownloadFormat::Html),
        ] {
            assert_eq!(parse_download_format(raw).unwrap(), format, "{raw:?}");
        }
        let err = parse_download_format(Some("pdf")).unwrap_err();
        assert!(err.to_string().contains("\"html\""), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_of_a_blog_post_reads_the_blog_post() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_blog_post_with_comment(&srv, "Shipped").await;
        let _env = EnvGuard::set(&srv.uri());

        let tmp = tempfile::tempdir().unwrap();
        let result = make_server()
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("777".to_string()),
                blog: true,
                space: None,
                output_dir: Some(tmp.path().to_string_lossy().to_string()),
                title_filter: None,
                concurrency: Some(1),
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap();
        let yaml = result.content[0].as_text().unwrap().text.clone();
        assert!(yaml.contains("777"), "{yaml}");
        // The page path is separated by `/` on every platform.
        assert!(yaml.contains("path: 777-release-notes/index.md"), "{yaml}");
        let jfm = std::fs::read_to_string(tmp.path().join("777-release-notes/index.md")).unwrap();
        assert!(jfm.contains("content_type: blogpost"), "{jfm}");
        let paths = request_paths(&srv).await;
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_refuses_a_blog_post_with_a_space() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());

        let tmp = tempfile::tempdir().unwrap();
        let err = make_server()
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("777".to_string()),
                blog: true,
                space: Some("ENG".to_string()),
                output_dir: Some(tmp.path().to_string_lossy().to_string()),
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("a space cannot be given"), "{err:?}");
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    /// A download of page 12345 into `output_dir`.
    fn download_page_params(
        output_dir: Option<&std::path::Path>,
        resume: bool,
    ) -> ConfluenceDownloadParams {
        ConfluenceDownloadParams {
            id: Some("12345".to_string()),
            blog: false,
            space: None,
            output_dir: output_dir.map(|dir| dir.to_string_lossy().into_owned()),
            title_filter: None,
            concurrency: Some(1),
            max_depth: Some(1),
            format: None,
            include_attachments: None,
            on_conflict: None,
            resume,
        }
    }

    /// rust-works/jiraiya#518: `resume` leaves a page that is in place as it
    /// is, and restores one whose file was deleted.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_resumes_an_earlier_download() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page(&srv, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let tmp = tempfile::tempdir().unwrap();
        let download = |resume| {
            let params = download_page_params(Some(tmp.path()), resume);
            async move {
                make_server()
                    .confluence_download(Parameters(params))
                    .await
                    .unwrap()
            }
        };
        let text = |result: CallToolResult| result.content[0].as_text().unwrap().text.clone();
        // A download that resumes nothing says nothing of resume.
        let fresh = text(download(false).await);
        assert!(!fresh.contains("skipped_by_resume"), "{fresh}");
        let file = tmp.path().join("12345-mock-page/index.md");
        std::fs::write(&file, "kept").unwrap();

        let yaml = text(download(true).await);

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
        assert!(yaml.contains("page_count: 1"), "{yaml}");
        assert!(yaml.contains("skipped_by_resume: 1\n"), "{yaml}");
        assert!(yaml.contains("  skipped_by_resume: true\n"), "{yaml}");

        std::fs::remove_file(&file).unwrap();
        let yaml = text(download(true).await);
        assert!(std::fs::read_to_string(&file).unwrap().contains("Mocked"));
        assert!(yaml.contains("skipped_by_resume: 0\n"), "{yaml}");
        assert!(!yaml.contains("skipped_by_resume: true"), "{yaml}");
    }

    /// The warning of a `manifest.json` that is not a download manifest reaches
    /// the client, which never sees the server's stderr.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_warns_of_a_manifest_it_cannot_resume_from() {
        use rmcp::{model::CallToolRequestParams, service::ServiceExt};

        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page(&srv, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let tmp = tempfile::tempdir().unwrap();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mcp, client) = tokio::join!(
            crate::mcp::JiraiyaServer::new().serve(server_io),
            ().serve(client_io)
        );
        let (mcp, client) = (mcp.unwrap(), client.unwrap());

        for (resume, said) in [
            (true, "so no page was skipped by resume; it is backed up"),
            (false, "was not a download manifest; it is backed up"),
        ] {
            std::fs::write(tmp.path().join("manifest.json"), "{\"12345\":").unwrap();
            let result = client
                .call_tool(
                    CallToolRequestParams::new("confluence_download").with_arguments(
                        serde_json::json!({
                            "id": "12345",
                            "output_dir": tmp.path().to_string_lossy(),
                            "resume": resume,
                        })
                        .as_object()
                        .unwrap()
                        .clone(),
                    ),
                )
                .await
                .unwrap();
            let blocks: Vec<&str> = result
                .content
                .iter()
                .map(|block| block.as_text().unwrap().text.as_str())
                .collect();
            let all = blocks.join("\n");
            assert!(all.contains("warnings:"), "{all}");
            assert!(all.contains(said), "{all}");
            assert_eq!(all.contains("skipped_by_resume: 0"), resume, "{all}");
        }

        client.cancel().await.unwrap();
        mcp.cancel().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_resume_without_output_dir_is_refused() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());

        let err = make_server()
            .confluence_download(Parameters(download_page_params(None, true)))
            .await
            .unwrap_err();

        assert!(err.message.contains("`output_dir`"), "{err:?}");
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_refuses_a_linked_manifest() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "private").unwrap();
        std::os::unix::fs::symlink(&secret, tmp.path().join("manifest.json")).unwrap();

        let err = make_server()
            .confluence_download(Parameters(download_page_params(Some(tmp.path()), true)))
            .await
            .unwrap_err();

        assert!(
            err.message.contains("symbolic links are not allowed"),
            "{err:?}"
        );
        assert!(!tmp.path().join(".backups").exists());
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    // ── router registration ────────────────────────────────────────

    #[test]
    fn tool_router_registers_all_confluence_tools() {
        let router = JiraiyaServer::confluence_tool_router();
        for name in [
            "confluence_read",
            "confluence_search",
            "confluence_create",
            "confluence_write",
            "confluence_delete",
            "confluence_publish",
            "confluence_restore",
            "confluence_move",
            "confluence_download",
            "confluence_children",
            "confluence_history",
            "confluence_comment_list",
            "confluence_comment_add",
            "confluence_comment_add_inline",
            "confluence_comment_replies",
            "confluence_comment_reply",
            "confluence_label_list",
            "confluence_label_add",
            "confluence_label_remove",
            "confluence_user_search",
            "confluence_user_get",
            "confluence_attachment_upload",
            "confluence_attachment_list",
            "confluence_attachment_download",
            "confluence_attachment_delete",
            "confluence_attachment_restore",
            "confluence_space_list",
            "confluence_space_pages",
            "confluence_compare",
            "confluence_compare_section",
        ] {
            assert!(router.has_route(name), "missing tool: {name}");
        }
    }

    // ── confluence_history handler / fetch_history_yaml ────────────

    async fn mock_history_endpoints(
        server: &wiremock::MockServer,
        page_id: &str,
        version: u32,
        results: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": page_id,
                    "title": "Sample",
                    "status": "current",
                    "spaceId": "1",
                    "version": {"number": version}
                })),
            )
            .mount(server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": results
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn fetch_history_yaml_returns_yaml() {
        let server = wiremock::MockServer::start().await;
        mock_history_endpoints(
            &server,
            "12",
            2,
            serde_json::json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "two", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": true},
            ]),
        )
        .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let yaml = fetch_history_yaml(&api, ConfluenceContentType::Page, "12", None, 20)
            .await
            .unwrap();
        assert!(yaml.contains("page:"));
        assert!(yaml.contains("title: Sample"));
        assert!(yaml.contains("number: 2"));
        assert!(yaml.contains("truncated: false"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_history_of_a_blog_post_reads_the_blogposts_collection() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "1", "version": {"number": 2}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/versions",
            ))
            .and(wiremock::matchers::query_param("limit", "20"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a"},
                        {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "a"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_history(Parameters(ConfluenceHistoryParams {
                id: "777".to_string(),
                blog: true,
                since: None,
                limit: None,
            }))
            .await
            .unwrap();
        let yaml = result.content[0].as_text().unwrap().text.clone();
        assert!(yaml.contains("content_type: blogpost"), "{yaml}");
        assert!(yaml.contains("title: Release notes"), "{yaml}");
        assert!(yaml.contains("number: 1"), "{yaml}");
    }

    #[tokio::test]
    async fn fetch_history_yaml_propagates_invalid_since() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = fetch_history_yaml(&api, ConfluenceContentType::Page, "12", Some("garbage"), 20)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid `since`"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_history_handler_success_via_mock() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_history_endpoints(
            &server,
            "12",
            1,
            serde_json::json!([
                {"number": 1, "createdAt": "2026-05-06T10:00:00Z", "authorId": "a", "message": "first", "minorEdit": false},
            ]),
        )
        .await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_history(Parameters(ConfluenceHistoryParams {
                id: "12".to_string(),
                blog: false,
                since: None,
                limit: Some(20),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_history_handler_invalid_since_returns_tool_error() {
        // Drives the `.map_err(tool_error)?` (line 760) by triggering an
        // error inside `fetch_history_yaml` via an invalid `since` value.
        let _lock = env_lock();
        let _env = EnvGuard::set("http://127.0.0.1:1");
        let result = make_server()
            .confluence_history(Parameters(ConfluenceHistoryParams {
                id: "12".to_string(),
                blog: false,
                since: Some("garbage".to_string()),
                limit: None,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(
            err.message.contains("Invalid `since`"),
            "got: {}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_history_handler_no_credentials_returns_tool_error() {
        let _lock = env_lock();
        clear_env();
        let result = make_server()
            .confluence_history(Parameters(ConfluenceHistoryParams {
                id: "12".to_string(),
                blog: false,
                since: None,
                limit: None,
            }))
            .await;
        assert!(result.is_err());
    }

    // ── Phase 2d: children / comment / label / user-search tests ───

    fn phase2d_mock_client(uri: &str) -> AtlassianClient {
        AtlassianClient::new(uri, "user@test.com", "token").unwrap()
    }

    fn phase2d_mock_api(server: &wiremock::MockServer) -> ConfluenceApi {
        ConfluenceApi::new(phase2d_mock_client(&server.uri()))
    }

    // ── ChildrenEntry::from ────────────────────────────────────────

    #[test]
    fn children_entry_from_child_page_copies_fields() {
        let entry = ChildrenEntry::from(ChildPage {
            content_type: "page".to_string(),
            id: "1".to_string(),
            title: "Page".to_string(),
            status: "current".to_string(),
            parent_id: Some("100".to_string()),
            space_key: Some("ENG".to_string()),
        });
        assert_eq!(entry.id, "1");
        assert_eq!(entry.title, "Page");
        assert_eq!(entry.status, "current");
        assert_eq!(entry.parent_id.as_deref(), Some("100"));
        assert_eq!(entry.space_key.as_deref(), Some("ENG"));
        assert!(entry.children.is_empty());
    }

    #[test]
    fn children_entry_serialize_skips_empty() {
        let entry = ChildrenEntry {
            content_type: None,
            id: "1".to_string(),
            title: "P".to_string(),
            status: String::new(),
            parent_id: None,
            space_key: None,
            children: Vec::new(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("status"));
        assert!(!json.contains("parent_id"));
        assert!(!json.contains("space_key"));
        assert!(!json.contains("children"));
    }

    // ── should_recurse ─────────────────────────────────────────────

    #[test]
    fn should_recurse_unlimited_when_max_is_zero() {
        assert!(should_recurse(1, 0));
        assert!(should_recurse(100, 0));
    }

    #[test]
    fn should_recurse_strictly_less_than_max() {
        assert!(should_recurse(1, 3));
        assert!(should_recurse(2, 3));
        assert!(!should_recurse(3, 3));
        assert!(!should_recurse(10, 3));
    }

    // ── to_entries ─────────────────────────────────────────────────

    #[test]
    fn to_entries_fills_missing_space_key() {
        let pages = vec![ChildPage {
            content_type: "page".to_string(),
            id: "1".to_string(),
            title: "P".to_string(),
            status: "current".to_string(),
            parent_id: None,
            space_key: None,
        }];
        let entries = to_entries(pages, Some("ENG"));
        assert_eq!(entries[0].space_key.as_deref(), Some("ENG"));
    }

    #[test]
    fn to_entries_preserves_existing_space_key() {
        let pages = vec![ChildPage {
            content_type: "page".to_string(),
            id: "1".to_string(),
            title: "P".to_string(),
            status: "current".to_string(),
            parent_id: None,
            space_key: Some("ORIG".to_string()),
        }];
        let entries = to_entries(pages, Some("OTHER"));
        assert_eq!(entries[0].space_key.as_deref(), Some("ORIG"));
    }

    #[test]
    fn to_entries_empty_input() {
        let entries = to_entries(Vec::new(), Some("ENG"));
        assert!(entries.is_empty());
    }

    // ── fetch_children_yaml ────────────────────────────────────────

    #[tokio::test]
    async fn fetch_children_yaml_requires_target() {
        let server = wiremock::MockServer::start().await;
        let api = phase2d_mock_api(&server);
        let err = fetch_children_yaml(&api, None, None, false, 0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Provide either"));
    }

    #[tokio::test]
    async fn fetch_children_yaml_by_id_non_recursive() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "title": "Alpha", "status": "current"},
                        {"id": "2", "title": "Beta", "status": "current"}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = fetch_children_yaml(&phase2d_mock_api(&server), Some("100"), None, false, 0)
            .await
            .unwrap();
        assert!(yaml.contains("Alpha"));
        assert!(yaml.contains("Beta"));
    }

    #[tokio::test]
    async fn fetch_children_yaml_by_space_propagates_space_key() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_no_root_containers(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "77"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/77/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "title": "Home", "status": "current"}]
                })),
            )
            .mount(&server)
            .await;

        let yaml = fetch_children_yaml(&phase2d_mock_api(&server), None, Some("ENG"), false, 0)
            .await
            .unwrap();
        assert!(yaml.contains("space_key: ENG"));
    }

    #[tokio::test]
    async fn fetch_children_yaml_recursive_respects_max_depth() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/1/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "2", "title": "Child", "status": "current"}]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/2/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let yaml = fetch_children_yaml(&phase2d_mock_api(&server), Some("1"), None, true, 1)
            .await
            .unwrap();
        assert!(yaml.contains("Child"));
    }

    #[tokio::test]
    async fn fetch_children_yaml_recursive_walks_tree() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/1/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "2", "title": "Mid", "status": "current"}]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/2/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "3", "title": "Leaf", "status": "current"}]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/3/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let yaml = fetch_children_yaml(&phase2d_mock_api(&server), Some("1"), None, true, 0)
            .await
            .unwrap();
        assert!(yaml.contains("Mid"));
        assert!(yaml.contains("Leaf"));
    }

    #[tokio::test]
    async fn fetch_children_yaml_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let err = fetch_children_yaml(&phase2d_mock_api(&server), Some("99"), None, false, 0)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── list_comments_yaml ─────────────────────────────────────────

    #[tokio::test]
    async fn list_comments_yaml_returns_yaml_sequence() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "c1",
                            "version": {"authorId": "alice", "createdAt": "2026-04-01T10:00:00Z"}
                        }
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Footer,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: c1"));
        assert!(yaml.contains("alice"));
        assert!(!yaml.contains("body_adf"), "{yaml}");
    }

    #[tokio::test]
    async fn list_comments_yaml_unlimited_when_limit_zero() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "c1", "version": {"authorId": "a", "createdAt": "t"}},
                        {"id": "c2", "version": {"authorId": "b", "createdAt": "t"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Footer,
            0,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: c1"));
        assert!(yaml.contains("id: c2"));
    }

    #[tokio::test]
    async fn list_comments_yaml_truncates_to_limit() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "c1", "version": {"authorId": "a", "createdAt": "t"}},
                        {"id": "c2", "version": {"authorId": "b", "createdAt": "t"}},
                        {"id": "c3", "version": {"authorId": "c", "createdAt": "t"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Footer,
            1,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: c1"));
        assert!(!yaml.contains("id: c2"));
    }

    #[tokio::test]
    async fn list_comments_yaml_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99/footer-comments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let err = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "99",
            CommentKindSelector::Footer,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn list_comments_yaml_inline_kind_hits_inline_endpoint_only() {
        // `Inline` must NOT hit `/footer-comments`; only `/inline-comments`.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "i1", "version": {"authorId": "bob", "createdAt": "2026-04-02T10:00:00Z"}}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Inline,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: i1"));
        assert!(yaml.contains("kind: inline"));
    }

    #[tokio::test]
    async fn list_comments_yaml_all_kind_merges_and_sorts() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "f1", "version": {"authorId": "alice", "createdAt": "2026-04-02T10:00:00Z"}}
                    ]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "i1", "version": {"authorId": "bob", "createdAt": "2026-04-01T10:00:00Z"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = list_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::All,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        // Inline (older) sorts before footer (newer).
        let i_pos = yaml.find("id: i1").expect("inline comment present");
        let f_pos = yaml.find("id: f1").expect("footer comment present");
        assert!(
            i_pos < f_pos,
            "inline (older) should precede footer (newer)"
        );
        assert!(yaml.contains("kind: inline"));
        assert!(yaml.contains("kind: footer"));
    }

    #[tokio::test]
    async fn list_comments_yaml_renders_jfm_by_default_and_adf_when_requested() {
        let server = wiremock::MockServer::start().await;
        let adf_str = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Check "},
                    {"type": "text", "text": "this", "marks": [{"type": "strong"}]}
                ]
            }]
        })
        .to_string();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "i1",
                        "version": {"authorId": "bob", "createdAt": "2026-04-02T10:00:00Z", "number": 1},
                        "resolutionStatus": "open",
                        "body": {"atlas_doc_format": {"value": adf_str}},
                        "properties": {
                            "inlineMarkerRef": "mark-1",
                            "inlineOriginalSelection": "rollout plan"
                        }
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = phase2d_mock_api(&server);
        let jfm_yaml = list_comments_yaml(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Inline,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&jfm_yaml).unwrap();
        let item = &parsed.as_sequence().unwrap()[0];
        assert_eq!(item["body"].as_str(), Some("Check **this**"), "{jfm_yaml}");
        assert!(item.get("body_adf").is_none(), "{jfm_yaml}");
        assert_eq!(
            item["inline_original_selection"].as_str(),
            Some("rollout plan"),
            "{jfm_yaml}"
        );
        assert_eq!(
            item["inline_marker_ref"].as_str(),
            Some("mark-1"),
            "{jfm_yaml}"
        );

        let adf_yaml = list_comments_yaml(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindSelector::Inline,
            25,
            ContentFormat::Adf,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&adf_yaml).unwrap();
        let item = &parsed.as_sequence().unwrap()[0];
        assert!(item.get("body").is_none(), "{adf_yaml}");
        assert_eq!(item["body_adf"]["type"].as_str(), Some("doc"), "{adf_yaml}");
    }

    #[tokio::test]
    async fn list_comment_replies_yaml_returns_yaml_sequence() {
        let server = wiremock::MockServer::start().await;
        let adf_str = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Agreed"}]}]
        })
        .to_string();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/parent1/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "r1",
                            "version": {"authorId": "alice", "createdAt": "2026-04-01T10:00:00Z"},
                            "body": {"atlas_doc_format": {"value": adf_str}}
                        }
                    ]
                })),
            )
            .mount(&server)
            .await;

        let api = phase2d_mock_api(&server);
        let yaml = list_comment_replies_yaml(
            &api,
            "parent1",
            CommentKind::Inline,
            0,
            25,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: r1"));
        assert!(yaml.contains("kind: inline"));
        assert!(yaml.contains("parent_comment_id: parent1"), "{yaml}");
        assert!(yaml.contains("body: Agreed"), "{yaml}");
        assert!(!yaml.contains("body_adf"), "{yaml}");

        let adf_yaml = list_comment_replies_yaml(
            &api,
            "parent1",
            CommentKind::Inline,
            0,
            25,
            ContentFormat::Adf,
        )
        .await
        .unwrap();
        assert!(adf_yaml.contains("body_adf:"), "{adf_yaml}");
        assert!(!adf_yaml.contains("body: Agreed"), "{adf_yaml}");
    }

    #[tokio::test]
    async fn list_comment_replies_yaml_lists_a_reply_to_a_footer_reply() {
        let server = wiremock::MockServer::start().await;
        for (parent, children) in [
            ("c1", serde_json::json!([{"id": "r1"}, {"id": "r3"}])),
            ("r1", serde_json::json!([{"id": "r2"}])),
            ("r2", serde_json::json!([])),
            ("r3", serde_json::json!([])),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/footer-comments/{parent}/children"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": children})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let yaml = list_comment_replies_yaml(
            &phase2d_mock_api(&server),
            "c1",
            CommentKind::Footer,
            0,
            0,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let listed: Vec<(&str, &str)> = parsed
            .as_sequence()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["id"].as_str().unwrap(),
                    r["parent_comment_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(listed, [("r1", "c1"), ("r2", "r1"), ("r3", "c1")]);
    }

    #[tokio::test]
    async fn list_comment_replies_yaml_says_when_it_stops_at_the_limit() {
        let server = wiremock::MockServer::start().await;
        for (parent, children) in [
            ("c1", serde_json::json!([{"id": "r1"}, {"id": "r2"}])),
            ("r1", serde_json::json!([])),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/footer-comments/{parent}/children"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": children})),
                )
                .mount(&server)
                .await;
        }

        let yaml = list_comment_replies_yaml(
            &phase2d_mock_api(&server),
            "c1",
            CommentKind::Footer,
            0,
            1,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(
            yaml.starts_with("# Showing the first 1 replies; pass `limit: 0` for all of them.\n"),
            "{yaml}"
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed.as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn limited_comments_yaml_says_when_comments_are_left_out() {
        let comment = |id: &str| ConfluenceComment {
            id: id.to_string(),
            author: "a".to_string(),
            kind: CommentKind::Footer,
            body_adf: None,
            created: "2026-04-01T10:30:00.000Z".to_string(),
            version: Some(1),
            updated: None,
            updated_by: None,
            resolution_status: Some("open".to_string()),
            inline_marker_ref: None,
            inline_original_selection: None,
            parent_comment_id: None,
        };
        let all =
            limited_comments_yaml(vec![comment("1"), comment("2")], 0, ContentFormat::Jfm).unwrap();
        assert!(!all.contains('#'), "{all}");
        assert!(all.contains("resolution_status: open"), "{all}");

        let some =
            limited_comments_yaml(vec![comment("1"), comment("2")], 1, ContentFormat::Jfm).unwrap();
        assert!(
            some.starts_with("# Showing 1 of 2 comments; pass `limit: 0` for all of them.\n"),
            "{some}"
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&some).unwrap();
        assert_eq!(parsed.as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn comments_to_yaml_marks_unrenderable_adf_and_warns() {
        let bad = ConfluenceComment {
            id: "c42".to_string(),
            author: "a".to_string(),
            kind: CommentKind::Footer,
            body_adf: Some(
                serde_json::json!({"version": 1, "type": "doc", "content": [{"content": []}]}),
            ),
            created: "2026-04-01T10:30:00.000Z".to_string(),
            version: Some(1),
            updated: None,
            updated_by: None,
            resolution_status: Some("open".to_string()),
            inline_marker_ref: None,
            inline_original_selection: None,
            parent_comment_id: None,
        };
        let (yaml, warned) = crate::atlassian::warnings::collect_sync(|| {
            comments_to_yaml(&[bad], ContentFormat::Jfm)
        });
        let yaml = yaml.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("comment c42"), "{warned:?}");
        assert!(warned[0].contains("`format: \"adf\"`"), "{warned:?}");

        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let item = &parsed.as_sequence().unwrap()[0];
        assert!(item.get("body").is_none(), "{yaml}");
        assert!(
            item["body_unrendered"]
                .as_str()
                .unwrap()
                .contains("format: \"adf\""),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn confluence_comment_handlers_reject_invalid_format() {
        let server = make_server();
        let list_err = server
            .confluence_comment_list(Parameters(ConfluenceCommentListParams {
                id: "12345".to_string(),
                blog: false,
                kind: None,
                limit: None,
                format: Some("xml".to_string()),
            }))
            .await
            .unwrap_err();
        assert!(list_err.message.contains("Invalid format"), "{list_err:?}");

        let replies_err = server
            .confluence_comment_replies(Parameters(ConfluenceCommentRepliesParams {
                comment_id: "c1".to_string(),
                kind: "footer".to_string(),
                max_depth: None,
                limit: None,
                format: Some("xml".to_string()),
            }))
            .await
            .unwrap_err();
        assert!(
            replies_err.message.contains("Invalid format"),
            "{replies_err:?}"
        );
    }

    // ── add_comment_result ─────────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_add_embeds_an_attachment_reference() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(
            &server,
            "12345",
            serde_json::json!([{"id": "att1", "title": "shot.png", "fileSize": 3, "fileId": "f-1"}]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .and(wiremock::matchers::body_string_contains("f-1"))
            .and(wiremock::matchers::body_string_contains("contentId-12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = JiraiyaServer::new()
            .confluence_comment_add(Parameters(
                serde_json::from_value(serde_json::json!({
                    "id": "12345",
                    "content": "![Step 1](attachment:shot.png)\n\nSee above.\n"
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_add_with_an_unknown_attachment_posts_nothing() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let error = JiraiyaServer::new()
            .confluence_comment_add(Parameters(
                serde_json::from_value(serde_json::json!({
                    "id": "12345",
                    "content": "![x](attachment:missing.png)"
                }))
                .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("Unknown attachment"), "{error:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_edit_embedding_needs_page_id() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());

        let error = JiraiyaServer::new()
            .confluence_comment_edit(Parameters(
                serde_json::from_value(serde_json::json!({
                    "comment_id": "c9",
                    "kind": "footer",
                    "content": "![x](attachment:shot.png)"
                }))
                .unwrap(),
            ))
            .await
            .unwrap_err();
        assert!(error.message.contains("needs `page_id`"), "{error:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_result_adds_the_jfm_that_embeds_it() {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "att2",
                        "title": "shot.png",
                        "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": "f-2"},
                        "container": {"id": "12345"}
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        tokio::fs::write(&path, b"png").await.unwrap();

        let yaml = upload_attachment_result(
            &phase2d_mock_api(&server),
            "12345",
            path.to_str().unwrap(),
            None,
            None,
            false,
        )
        .await
        .unwrap();

        assert!(yaml.contains("file_id: f-2"), "{yaml}");
        assert!(
            yaml.contains(r#"jfm: "![shot.png](){type=file id=f-2 collection=contentId-12345}""#),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn add_comment_result_converts_markdown_and_posts() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = add_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "Hello **world**",
            false,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["ok"], serde_norway::Value::Bool(true));
        assert_eq!(parsed["id"].as_str(), Some("12345"));
        assert_eq!(parsed["comment_id"].as_str(), Some("c9"));
        assert_eq!(parsed["kind"].as_str(), Some("footer"));
        assert_eq!(
            parsed["message"].as_str(),
            Some("Added footer comment c9 to page 12345.")
        );
    }

    #[tokio::test]
    async fn add_comment_result_reports_a_comment_confluence_did_not_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = add_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "Hello",
            false,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["ok"], serde_norway::Value::Bool(true));
        assert!(parsed.get("comment_id").is_none(), "{yaml}");
        assert!(
            parsed["message"]
                .as_str()
                .unwrap()
                .contains("Confluence did not return its ID"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn add_comment_result_rejects_invalid_adf_nesting() {
        // Issue #714: invalid markdown body short-circuits before any HTTP
        // call. The footer-comments mock is intentionally absent so any
        // request would be a clear test failure.
        let server = wiremock::MockServer::start().await;
        let bad_jfm = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        let err = add_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            bad_jfm,
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn add_comment_result_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let err = add_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "hello",
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── reply_comment_result ───────────────────────────────────────

    #[tokio::test]
    async fn reply_comment_result_reports_new_id_and_thread() {
        let server = wiremock::MockServer::start().await;
        // The comment named is itself an inline reply; Confluence attaches the
        // new reply to the thread's first comment.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/r1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "r1", "parentCommentId": "c1", "version": {"number": 1}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "c1", "resolutionStatus": "open", "version": {"number": 1}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "parentCommentId": "r1",
                "body": {"representation": "atlas_doc_format"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "n1", "parentCommentId": "c1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = reply_comment_result(
            &phase2d_mock_api(&server),
            "r1",
            CommentKind::Inline,
            "Thanks **all**",
            false,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["ok"], serde_norway::Value::Bool(true));
        assert_eq!(parsed["id"].as_str(), Some("n1"));
        assert_eq!(parsed["kind"].as_str(), Some("inline"));
        assert_eq!(parsed["parent_comment_id"].as_str(), Some("c1"));
        assert_eq!(
            parsed["message"].as_str(),
            Some("Added reply n1 to inline comment c1.")
        );
        let notes = parsed["notes"].as_sequence().unwrap();
        assert_eq!(notes.len(), 1, "{yaml}");
        assert!(notes[0]
            .as_str()
            .unwrap()
            .contains("Comment r1 is a reply, so the reply joined the thread of comment c1"));
    }

    #[tokio::test]
    async fn reply_comment_result_reports_a_reply_confluence_did_not_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "c1", "version": {"number": 1}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"parentCommentId": "c1"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = reply_comment_result(
            &phase2d_mock_api(&server),
            "c1",
            CommentKind::Footer,
            "Thanks",
            false,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["ok"], serde_norway::Value::Bool(true));
        assert!(parsed.get("id").is_none(), "{yaml}");
        assert_eq!(parsed["kind"].as_str(), Some("footer"));
        assert_eq!(parsed["parent_comment_id"].as_str(), Some("c1"));
        assert_eq!(
            parsed["message"].as_str(),
            Some(
                "Added reply to footer comment c1. Confluence did not return its ID; \
                 `confluence_comment_replies` with `comment_id: c1` and `kind: footer` \
                 shows it."
            )
        );
        assert!(parsed.get("notes").is_none(), "{yaml}");
    }

    #[tokio::test]
    async fn reply_comment_result_notes_a_resolved_thread() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "c1",
                    "resolutionStatus": "resolved",
                    "version": {"number": 2}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "n2", "parentCommentId": "c1"})),
            )
            .mount(&server)
            .await;

        let yaml = reply_comment_result(
            &phase2d_mock_api(&server),
            "c1",
            CommentKind::Inline,
            "ok",
            false,
        )
        .await
        .unwrap();
        assert!(
            yaml.contains("The thread stays resolved; `confluence_comment_reopen` on comment c1"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn reply_comment_result_rejects_invalid_adf_before_any_request() {
        // No mocks: any request would fail the test with a connection error
        // message rather than the nesting one.
        let server = wiremock::MockServer::start().await;
        let bad_jfm = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        let err = reply_comment_result(
            &phase2d_mock_api(&server),
            "c1",
            CommentKind::Footer,
            bad_jfm,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── edit / delete / resolve comment ────────────────────────────

    #[tokio::test]
    async fn edit_comment_result_fetches_version_then_puts() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = edit_comment_result(
            &phase2d_mock_api(&server),
            "c9",
            CommentKind::Footer,
            "hi",
            None,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok: true"));
        assert!(yaml.contains("updated"));
    }

    #[tokio::test]
    async fn delete_comment_result_without_confirm_refuses() {
        // No mocks: any HTTP call would be a test failure.
        let server = wiremock::MockServer::start().await;
        let err = delete_comment_result(
            &phase2d_mock_api(&server),
            "c9",
            CommentKind::Inline,
            true,
            false,
            false,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to delete comment c9"));
        assert!(msg.contains("confirm: true"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Answers the reads of `kind` comment `id`, whose replies are `replies`.
    async fn mount_thread(server: &wiremock::MockServer, kind: &str, id: &str, replies: &[&str]) {
        let route = format!("/wiki/api/v2/{kind}-comments/{id}");
        crate::test_support::mount_delete_target(server, &route, serde_json::json!({"id": id}))
            .await;
        let results: Vec<_> = replies
            .iter()
            .map(|reply| serde_json::json!({"id": reply}))
            .collect();
        crate::test_support::mount_delete_target(
            server,
            &format!("{route}/children"),
            serde_json::json!({"results": results}),
        )
        .await;
    }

    /// rust-works/jiraiya#496: `confirm` authorises the delete, not one of a
    /// comment of the other kind, nor of one with replies.
    #[tokio::test]
    async fn delete_comment_result_refuses_the_wrong_kind_and_unallowed_replies() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "footer", "c9", &["c10"]).await;
        let api = phase2d_mock_api(&server);
        for (kind, orphan_replies, expected) in [
            (
                CommentKind::Inline,
                true,
                "Comment c9 is a footer comment, not an inline comment, so nothing was deleted",
            ),
            (
                CommentKind::Footer,
                false,
                "To delete it anyway, set `orphan_replies: true`",
            ),
        ] {
            let err = delete_comment_result(&api, "c9", kind, orphan_replies, true, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{err}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_result_warns_of_the_replies_it_left() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "footer", "c9", &["c10"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/c9"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = delete_comment_result(
            &phase2d_mock_api(&server),
            "c9",
            CommentKind::Footer,
            true,
            true,
            false,
        )
        .await
        .unwrap();
        assert!(
            yaml.starts_with(
                "warnings:\n- \"Footer comment c9 had 1 direct reply (c10) when it was deleted."
            ),
            "{yaml}"
        );
        // The warnings and the result are one YAML document (issue #340).
        let (result, _) = parse_with_warnings(&yaml);
        assert_eq!(result["ok"], true, "{yaml}");
    }

    /// rust-works/jiraiya#683: the result names the mark the delete leaves.
    #[tokio::test]
    async fn delete_comment_result_says_the_highlight_mark_stays() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/inline-comments/c9",
            serde_json::json!({"id": "c9", "properties": {"inlineMarkerRef": "m-1"}}),
        )
        .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/inline-comments/c9/children",
            serde_json::json!({"results": []}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c9"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = delete_comment_result(
            &phase2d_mock_api(&server),
            "c9",
            CommentKind::Inline,
            false,
            true,
            false,
        )
        .await
        .unwrap();
        let result: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let message = result["message"].as_str().unwrap();
        assert!(
            message.starts_with(
                "Comment c9 deleted. Confluence leaves the body as it was, so any highlight \
                 mark there with annotation-id m-1 stays"
            ),
            "{message}"
        );
    }

    /// rust-works/jiraiya#496: every comment tool given a footer comment as an
    /// inline one, or the reverse, says so and changes nothing.
    #[tokio::test]
    async fn comment_tools_refuse_a_comment_of_the_other_kind() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/footer-comments/c9",
            serde_json::json!({"id": "c9"}),
        )
        .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/inline-comments/c9/children",
            serde_json::json!({"results": []}),
        )
        .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/pages/12345/inline-comments",
            serde_json::json!({"results": []}),
        )
        .await;
        let api = phase2d_mock_api(&server);
        let inline = CommentKind::Inline;
        let page = ConfluenceContentType::Page;
        for (result, expected) in [
            (
                edit_comment_result(&api, "c9", inline, "hi", None, false).await,
                "not an inline comment, so nothing was changed",
            ),
            (
                reply_comment_result(&api, "c9", inline, "hi", false).await,
                "not an inline comment, so nothing was posted",
            ),
            (
                list_comment_replies_yaml(&api, "c9", inline, 0, 0, ContentFormat::Jfm).await,
                "not an inline comment, so nothing was listed",
            ),
            (
                set_comment_resolved_result(&api, "c9", true).await,
                "only inline comments can be resolved",
            ),
            (
                set_comment_resolved_result(&api, "c9", false).await,
                "only inline comments can be reopened",
            ),
            (
                reanchor_comment_result(&api, page, "12345", "c9", "text", None, false, false)
                    .await,
                "only inline comments have an anchor to move",
            ),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("Comment c9 is a footer comment"), "{err}");
            assert!(err.contains(expected), "{err}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_result_with_confirm_deletes() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "inline", "c9", &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c9"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = delete_comment_result(
            &phase2d_mock_api(&server),
            "c9",
            CommentKind::Inline,
            false,
            true,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok: true"), "{yaml}");
        assert!(yaml.contains("deleted"));
        // No replies, so nothing to warn of.
        assert!(!yaml.contains("warnings"), "{yaml}");
    }

    // ── dry runs of deletes and removals (rust-works/jiraiya#541) ──

    const DRY_RUN_ACCOUNT: &str = "123456:00000000-0000-0000-0000-00000000000a";

    #[tokio::test]
    async fn a_comment_delete_dry_run_names_the_comment_and_deletes_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "inline", "c9", &[]).await;
        let api = phase2d_mock_api(&server);

        let yaml = delete_comment_result(&api, "c9", CommentKind::Inline, false, false, true)
            .await
            .unwrap();

        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(
            yaml.contains("outcome: Inline comment c9 would be deleted."),
            "{yaml}"
        );
        assert!(yaml.contains("method: DELETE"), "{yaml}");
        assert!(
            yaml.contains("path: /wiki/api/v2/inline-comments/c9"),
            "{yaml}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_comment_delete_dry_run_treats_replies_as_the_delete_does() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "footer", "c9", &["c10"]).await;
        let api = phase2d_mock_api(&server);
        let footer = CommentKind::Footer;

        let err = delete_comment_result(&api, "c9", footer, false, true, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("set `orphan_replies: true`"), "{err}");

        let yaml = delete_comment_result(&api, "c9", footer, true, false, true)
            .await
            .unwrap();
        assert!(yaml.contains("would be deleted. It has "), "{yaml}");
        assert!(yaml.contains("c10"), "{yaml}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_comment_delete_dry_run_on_server_dc_names_the_content_path() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/content/12",
            serde_json::json!({
                "id": "12", "type": "comment", "extensions": {"location": "footer"}
            }),
        )
        .await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/content/12/child/comment",
            serde_json::json!({"results": []}),
        )
        .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);

        let yaml = delete_comment_result(&api, "12", CommentKind::Footer, false, false, true)
            .await
            .unwrap();

        assert!(
            yaml.contains("outcome: Footer comment 12 would be deleted."),
            "{yaml}"
        );
        assert!(yaml.contains("path: /rest/api/content/12\n"), "{yaml}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_label_removal_dry_run_says_which_labels_are_there() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        let api = phase2d_mock_api(&server);
        let page = ConfluenceContentType::Page;

        let both = ["draft".to_string(), "stale".to_string()];
        let yaml = remove_labels_result(&api, page, "12345", &both, false, true)
            .await
            .unwrap();
        assert!(
            yaml.contains("1 label(s) would be removed from page 12345: draft."),
            "{yaml}"
        );
        assert!(yaml.contains("Not on page 12345: stale."), "{yaml}");
        // The call sends a request only for the name that is there.
        assert_eq!(yaml.matches("method: DELETE").count(), 1, "{yaml}");
        assert!(yaml.contains("label?name=draft"), "{yaml}");
        assert!(!yaml.contains("name=stale"), "{yaml}");

        let only = ["draft".to_string()];
        let yaml = remove_labels_result(&api, page, "12345", &only, false, true)
            .await
            .unwrap();
        assert!(!yaml.contains("Not on"), "{yaml}");

        let absent = ["stale".to_string()];
        let yaml = remove_labels_result(&api, page, "12345", &absent, false, true)
            .await
            .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: 'No labels would be removed from page 12345: it does not \
             have label(s) stale.'\nchanged: false\n"
        );

        let bad = ["  ".to_string()];
        assert!(remove_labels_result(&api, page, "12345", &bad, false, true)
            .await
            .is_err());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_attachment_delete_dry_run_says_what_each_delete_would_do() {
        let server = wiremock::MockServer::start().await;
        for (id, status) in [("att1", "current"), ("att2", "trashed")] {
            crate::test_support::mount_delete_target(
                &server,
                &format!("/wiki/api/v2/attachments/{id}"),
                serde_json::json!({
                    "id": id, "title": "a.png", "status": status, "pageId": "12345"
                }),
            )
            .await;
        }
        let api = phase2d_mock_api(&server);

        for (id, purge, outcome, queries) in [
            (
                "att1",
                false,
                "Attachment att1 (a.png on page 12345) would be moved to the trash.",
                &[""][..],
            ),
            (
                "att1",
                true,
                "Attachment att1 (a.png on page 12345) would be moved to the trash, then purged \
                 (deleted permanently).",
                &["", "?purge=true"],
            ),
            (
                "att2",
                true,
                "Trashed attachment att2 (a.png on page 12345) would be purged from the trash \
                 (deleted permanently).",
                &["?purge=true"],
            ),
        ] {
            let yaml = delete_attachment_result(&api, id, purge, false, true)
                .await
                .unwrap();
            let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
            assert_eq!(parsed["outcome"].as_str(), Some(outcome), "{yaml}");
            let requests: Vec<_> = parsed["requests"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|request| {
                    assert_eq!(request["method"].as_str(), Some("DELETE"), "{yaml}");
                    request["path"].as_str().unwrap().to_string()
                })
                .collect();
            let expected: Vec<_> = queries
                .iter()
                .map(|query| format!("/wiki/api/v2/attachments/{id}{query}"))
                .collect();
            assert_eq!(requests, expected, "{yaml}");
        }

        let err = delete_attachment_result(&api, "att2", false, true, true)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("Deleting attachment att2 (a.png on page 12345) would be refused"),
            "{err}"
        );
        assert!(err.contains("already in the trash"), "{err}");

        let err = delete_attachment_result(&api, "att9", false, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("att9 does not exist"), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_attachment_delete_dry_run_on_server_dc_lists_both_requests() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/content/12",
            serde_json::json!({
                "id": "12", "type": "attachment", "title": "a.png", "status": "current"
            }),
        )
        .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let yaml = delete_attachment_result(&ConfluenceApi::new(client), "12", true, false, true)
            .await
            .unwrap();

        assert!(
            yaml.contains("would be moved to the trash, then purged (deleted permanently)."),
            "{yaml}"
        );
        assert!(yaml.contains("path: /rest/api/content/12\n"), "{yaml}");
        assert!(
            yaml.contains("path: /rest/api/content/12?status=trashed"),
            "{yaml}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_watcher_removal_dry_run_says_whether_there_is_a_watch() {
        let server = wiremock::MockServer::start().await;
        for (id, watching) in [("12345", true), ("999", false)] {
            crate::test_support::mount_delete_target(
                &server,
                &format!("/wiki/rest/api/user/watch/content/{id}"),
                serde_json::json!({"watching": watching}),
            )
            .await;
        }
        let api = phase2d_mock_api(&server);
        let watched = WatchTarget::Content("12345");

        let yaml = remove_watcher_result(&api, watched, None, false, true)
            .await
            .unwrap();
        assert!(yaml.contains("Your watch of "), "{yaml}");
        assert!(yaml.contains("would be removed."), "{yaml}");
        assert!(
            yaml.contains("path: /wiki/rest/api/user/watch/content/12345"),
            "{yaml}"
        );

        let yaml = remove_watcher_result(&api, watched, Some(DRY_RUN_ACCOUNT), false, true)
            .await
            .unwrap();
        assert!(
            yaml.contains(&format!("Watcher {DRY_RUN_ACCOUNT} of ")),
            "{yaml}"
        );
        assert!(yaml.contains("?accountId="), "{yaml}");

        let unwatched = WatchTarget::Content("999");
        for (account, who) in [
            (None, "You are not watching".to_string()),
            (
                Some(DRY_RUN_ACCOUNT),
                format!("{DRY_RUN_ACCOUNT} is not watching"),
            ),
        ] {
            let yaml = remove_watcher_result(&api, unwatched, account, false, true)
                .await
                .unwrap();
            assert!(yaml.contains("changed: false"), "{yaml}");
            assert!(yaml.contains(&who), "{yaml}");
        }

        let missing = WatchTarget::Content("404");
        let err = remove_watcher_result(&api, missing, None, false, true)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("so nothing was removed"),
            "{err:#}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_restriction_revoke_dry_run_says_whether_it_is_in_place() {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        crate::test_support::mount_content_restrictions(
            &server,
            "12345",
            "folder",
            (&[], &[("g-1", "devs")]),
            (&[], &[]),
        )
        .await;
        let api = phase2d_mock_api(&server);

        let yaml =
            revoke_restriction_result(&api, "12345", "read", None, Some("devs"), false, true)
                .await
                .unwrap();
        assert!(
            yaml.contains(
                "The read restriction on folder 12345 from group devs (g-1) would be revoked."
            ),
            "{yaml}"
        );
        assert!(
            yaml.contains(
                "path: /wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/g-1"
            ),
            "{yaml}"
        );

        let yaml = revoke_restriction_result(
            &api,
            "12345",
            "update",
            Some(DRY_RUN_ACCOUNT),
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            format!(
                "dry_run: true\noutcome: Folder 12345 has no update restriction for user \
                 {DRY_RUN_ACCOUNT}; nothing would be revoked.\nchanged: false\n"
            )
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A confirmed revoke of a restriction that is not in place sends nothing
    /// and succeeds, on a folder as on a page (rust-works/jiraiya#796), and one
    /// on content that does not exist still fails (rust-works/jiraiya#709).
    #[tokio::test]
    async fn a_confirmed_revoke_of_an_absent_restriction_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        crate::test_support::mount_restricted_content(&server, "12345", "folder").await;
        let api = phase2d_mock_api(&server);

        let yaml =
            revoke_restriction_result(&api, "12345", "read", None, Some("devs"), true, false)
                .await
                .unwrap();
        let result: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(
            result,
            serde_json::json!({
                "status": "ok",
                "changed": false,
                "message": "Folder 12345 has no read restriction for group devs (g-1); nothing \
                            was revoked.",
                "group": {"id": "g-1", "name": "devs"},
            })
        );

        let err = revoke_restriction_result(
            &api,
            "404",
            "read",
            Some(DRY_RUN_ACCOUNT),
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "Content 404 does not exist, or you cannot see it, so nothing was revoked"
            ),
            "{err:#}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#814: revoking `read` from a subject that also holds
    /// `update` on content that would stay view-restricted is refused for both
    /// dry runs and confirmed calls, with nothing sent.
    #[tokio::test]
    async fn a_restriction_revoke_refuses_read_when_subject_also_holds_update() {
        for (confirm, dry_run) in [(false, true), (true, false)] {
            let server = wiremock::MockServer::start().await;
            mount_devs_group(&server).await;
            crate::test_support::mount_content_restrictions(
                &server,
                "12345",
                "page",
                (&[DRY_RUN_ACCOUNT], &[("g-1", "devs")]),
                (&[DRY_RUN_ACCOUNT], &[("g-1", "devs")]),
            )
            .await;
            let api = phase2d_mock_api(&server);
            let err = revoke_restriction_result(
                &api,
                "12345",
                "read",
                None,
                Some("devs"),
                confirm,
                dry_run,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("Revoke update first"),
                "confirm={confirm} dry_run={dry_run}: {err}"
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// A read of the restriction that fails otherwise than with a 404 does not
    /// say it is absent, so the call fails with nothing sent.
    #[tokio::test]
    async fn a_revoke_whose_read_fails_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let api = phase2d_mock_api(&server);

        let err = revoke_restriction_result(
            &api,
            "12345",
            "read",
            Some(DRY_RUN_ACCOUNT),
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A confirmed label removal sends a request only for the names that are
    /// there, and succeeds when none is (rust-works/jiraiya#709).
    #[tokio::test]
    async fn a_confirmed_label_removal_skips_the_labels_that_are_not_there() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "Draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let api = phase2d_mock_api(&server);
        let page = ConfluenceContentType::Page;
        let parsed = |yaml: String| serde_norway::from_str::<serde_json::Value>(&yaml).unwrap();

        // Confluence ignores a label's case.
        let some = ["stale".to_string(), "Draft".to_string(), "old".to_string()];
        let yaml = remove_labels_result(&api, page, "12345", &some, true, false)
            .await
            .unwrap();
        assert_eq!(
            parsed(yaml),
            serde_json::json!({
                "ok": true,
                "message": "Removed 1 label(s) from page 12345. Not on page 12345: stale, old.",
                "id": "12345",
                "labels": ["Draft"],
                "not_present": ["stale", "old"],
            })
        );

        let none = ["stale".to_string()];
        let yaml = remove_labels_result(&api, page, "12345", &none, true, false)
            .await
            .unwrap();
        assert_eq!(
            parsed(yaml),
            serde_json::json!({
                "ok": true,
                "message": "Removed no labels from page 12345. Not on page 12345: stale.",
                "id": "12345",
                "not_present": ["stale"],
            })
        );
        assert_eq!(crate::test_support::writes_sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn set_comment_resolved_result_resolves() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 4},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/c9"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = set_comment_resolved_result(&phase2d_mock_api(&server), "c9", true)
            .await
            .unwrap();
        assert!(yaml.contains("resolved"));
    }

    #[tokio::test]
    async fn upload_attachment_result_uploads_to_a_draft() {
        use wiremock::matchers::{method, path, query_param};
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"type": "page", "status": "draft"})),
            )
            .mount(&server)
            .await;
        // Without `status=draft` nothing matches, which wiremock answers 404.
        wiremock::Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .and(query_param("status", "draft"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-9", "title": "x.txt"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        tokio::fs::write(&path, b"new bytes").await.unwrap();

        let yaml = upload_attachment_result(
            &phase2d_mock_api(&server),
            "12345",
            path.to_str().unwrap(),
            None,
            None,
            false,
        )
        .await
        .unwrap();

        assert!(yaml.contains("att-9"), "{yaml}");
    }

    #[tokio::test]
    async fn update_attachment_result_refuses_a_trashed_attachment() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "hello.txt", "pageId": "12345", "status": "trashed"
                })),
            )
            .mount(&server)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();

        let error = update_attachment_result(
            &phase2d_mock_api(&server),
            "12345",
            "att-1",
            file.path().to_str().unwrap(),
            None,
            None,
            false,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("att-1 is in the trash"), "{error}");
        assert!(error.contains("`confluence_attachment_upload`"), "{error}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn update_attachment_result_posts_new_version() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "x.txt", "version": {"number": 3}
                })),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        tokio::fs::write(&path, b"new bytes").await.unwrap();

        crate::test_support::mount_attachment_on_page(&server, "att-1", "12345", "x.txt").await;

        let yaml = update_attachment_result(
            &phase2d_mock_api(&server),
            "12345",
            "att-1",
            path.to_str().unwrap(),
            None,
            Some("v3"),
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("att-1"));
    }

    // ── add_inline_comment_result ──────────────────────────────────

    /// Mounts a page fetch returning a page whose body contains `anchor_text`.
    async fn mock_page_with_anchor(server: &wiremock::MockServer, id: &str, anchor_text: &str) {
        let adf_value = format!(
            "{{\"version\":1,\"type\":\"doc\",\"content\":[{{\"type\":\"paragraph\",\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}]}}",
            serde_json::Value::String(anchor_text.to_string())
        );
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Mock Page",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": adf_value}}
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn add_inline_comment_result_resolves_anchor_and_posts() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "the anchored phrase").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = add_inline_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "comment body",
            "the anchored phrase",
            None,
            false,
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["ok"], serde_norway::Value::Bool(true));
        assert_eq!(parsed["id"].as_str(), Some("12345"));
        assert_eq!(parsed["comment_id"].as_str(), Some("ic1"));
        assert_eq!(parsed["kind"].as_str(), Some("inline"));
        assert_eq!(
            parsed["message"].as_str(),
            Some(
                "Added inline comment ic1 to page 12345, anchored to \"the anchored phrase\" \
                 (occurrence 1 of 1)."
            )
        );
    }

    #[tokio::test]
    async fn add_inline_comment_result_anchor_not_found() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "something else entirely").await;

        let err = add_inline_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "body",
            "the anchored phrase",
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn add_inline_comment_result_ambiguous_with_explicit_match_index() {
        // Page body has the anchor twice — agent picks occurrence 2.
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "phrase here and phrase again").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "inlineCommentProperties": {
                    "textSelection": "phrase",
                    "textSelectionMatchCount": 2,
                    "textSelectionMatchIndex": 1
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic2"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = add_inline_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "comment body",
            "phrase",
            Some(2),
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("occurrence 2 of 2"));
    }

    #[tokio::test]
    async fn add_inline_comment_result_rejects_invalid_adf_nesting() {
        // Body parses to invalid ADF — short-circuits before any HTTP call.
        let server = wiremock::MockServer::start().await;
        let bad_jfm = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        let err = add_inline_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            bad_jfm,
            "anchor",
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"));
    }

    // ── list_labels_yaml ───────────────────────────────────────────

    #[tokio::test]
    async fn list_labels_yaml_returns_yaml_sequence() {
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
            .mount(&server)
            .await;

        let yaml = list_labels_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            0,
        )
        .await
        .unwrap();
        assert!(yaml.contains("architecture"));
        assert!(yaml.contains("draft"));
    }

    #[tokio::test]
    async fn list_labels_yaml_respects_limit() {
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
            .mount(&server)
            .await;

        let yaml = list_labels_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            1,
        )
        .await
        .unwrap();
        assert!(yaml.contains("architecture"));
        assert!(!yaml.contains("draft"));
    }

    #[tokio::test]
    async fn list_labels_yaml_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/404/labels"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let err = list_labels_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "404",
            0,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Answers the read of page 12345's labels, `names`, that a label change
    /// makes first, to tell what the ID is.
    async fn mount_page_labels(server: &wiremock::MockServer, names: &[&str]) {
        let results: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({"id": "1", "name": name, "prefix": "global"}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .mount(server)
            .await;
    }

    // ── add_labels_result ──────────────────────────────────────────

    #[tokio::test]
    async fn add_labels_result_posts_and_returns_confirmation() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"prefix": "global", "name": "arch", "id": "1"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let yaml = add_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &["arch".to_string()],
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok: true"));
        assert!(yaml.contains("arch"));
        assert!(yaml.contains("Added 1 label"));
    }

    #[tokio::test]
    async fn add_labels_result_rejects_empty_labels() {
        let server = wiremock::MockServer::start().await;
        let err = add_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &[],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("at least one label"));
    }

    #[tokio::test]
    async fn add_labels_result_refuses_forbidden_characters_before_sending() {
        let server = wiremock::MockServer::start().await;
        let labels = ["good", "inv:colon", "a&b"].map(String::from);

        let err = add_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &labels,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(
            err.starts_with(
                "Invalid label names \"inv:colon\" (has ':'), \"a&b\" (has '&'): Confluence \
                 does not allow"
            ),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_result_refuses_a_long_or_nul_label_before_sending() {
        let server = wiremock::MockServer::start().await;
        let long = "😀".repeat(128);
        let labels = ["good", long.as_str(), "a\0b"].map(String::from);

        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let err = add_labels_result(&phase2d_mock_api(&server), content_type, "12345", &labels)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                err.starts_with("Invalid label name \"a\\0b\" (has '\\0'): "),
                "{err}"
            );
            assert!(
                err.contains(&format!(
                    "Invalid label name \"{}…\" (256 long): Confluence allows at most 255",
                    long.chars().take(40).collect::<String>()
                )),
                "{err}"
            );
            assert!(err.ends_with("Nothing was added."), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_labels_result_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .mount(&server)
            .await;

        let err = add_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &["x".to_string()],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    // ── remove_labels_result ───────────────────────────────────────

    #[tokio::test]
    async fn remove_labels_result_requires_confirm_true() {
        let server = wiremock::MockServer::start().await;
        let err = remove_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &["draft".to_string()],
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("confirm: true"));
    }

    #[tokio::test]
    async fn remove_labels_result_deletes_each_label_with_confirm() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft", "old"]).await;
        for label in &["draft", "old"] {
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/content/12345/label",
                ))
                .and(wiremock::matchers::query_param("name", *label))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }

        let yaml = remove_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &["draft".to_string(), "old".to_string()],
            true,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("ok: true"));
        assert!(yaml.contains("Removed 2 label"));
    }

    #[tokio::test]
    async fn remove_labels_result_rejects_empty_labels() {
        let server = wiremock::MockServer::start().await;
        let err = remove_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &[],
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("at least one label"));
    }

    #[tokio::test]
    async fn remove_labels_result_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let err = remove_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &["draft".to_string()],
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    /// A failed removal still says which of the names given were not there,
    /// and so were not sent.
    #[tokio::test]
    async fn remove_labels_result_names_the_absent_labels_when_a_removal_fails() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let labels = ["stale".to_string(), "draft".to_string()];
        let err = remove_labels_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &labels,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Removing label(s) draft from page 12345 failed. Not on page 12345: stale."
        );
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn copy_result_names_the_requested_title_only_when_it_changed() {
        for (stored, changed) in [("Report", false), ("Report (2)", true)] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "2", "title": stored})),
                )
                .mount(&server)
                .await;

            let yaml = copy_result(
                &phase2d_mock_api(&server),
                "1",
                &CopyDestination::ParentPage("3".to_string()),
                "Report",
                CopyOptions::default(),
            )
            .await
            .unwrap();

            let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
            assert_eq!(value["id"].as_str(), Some("2"), "{yaml}");
            assert_eq!(value["title"].as_str(), Some(stored), "{yaml}");
            assert_eq!(
                value["requested_title"].as_str().is_some(),
                changed,
                "{yaml}"
            );
        }
    }

    // ── run_confluence_copy ────────────────────────────────────────

    /// Copy parameters for page 12345.
    fn copy_params() -> ConfluenceCopyParams {
        ConfluenceCopyParams {
            page_id: "12345".to_string(),
            ..ConfluenceCopyParams::default()
        }
    }

    /// A wait that polls at once and gives up quickly.
    const FAST_WAIT: LongTaskWait = Some((
        std::time::Duration::from_millis(1),
        std::time::Duration::from_secs(5),
    ));

    #[tokio::test]
    async fn run_confluence_copy_sends_a_single_copy_to_a_space() {
        let server = wiremock::MockServer::start().await;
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
                "copyLabels": false,
                "copyCustomContents": false
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99", "title": "Top"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let params = ConfluenceCopyParams {
            space_key: Some("ENG".to_string()),
            title: Some("Top".to_string()),
            include: Some(vec![CopyItem::Permissions]),
            ..copy_params()
        };
        let yaml = run_confluence_copy(
            &phase2d_mock_api(&server),
            &params,
            None,
            &TaskCall::default(),
        )
        .await
        .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["id"].as_str(), Some("99"), "{yaml}");
        assert_eq!(value["title"].as_str(), Some("Top"), "{yaml}");
    }

    #[tokio::test]
    async fn run_confluence_copy_refuses_parameters_that_do_not_fit_the_mode() {
        let server = wiremock::MockServer::start().await;
        let parent = || Some("456".to_string());
        let cases = [
            // Single-page copy: one destination and a title, no title options.
            (
                ConfluenceCopyParams {
                    title: Some("T".to_string()),
                    ..copy_params()
                },
                "exactly one of",
            ),
            (
                ConfluenceCopyParams {
                    parent_id: parent(),
                    space_key: Some("ENG".to_string()),
                    title: Some("T".to_string()),
                    ..copy_params()
                },
                "exactly one of",
            ),
            (
                ConfluenceCopyParams {
                    parent_id: parent(),
                    ..copy_params()
                },
                "`title`",
            ),
            (
                ConfluenceCopyParams {
                    parent_id: parent(),
                    title: Some("T".to_string()),
                    title_prefix: Some("X".to_string()),
                    ..copy_params()
                },
                "only with `recursive: true`",
            ),
            (
                ConfluenceCopyParams {
                    parent_id: parent(),
                    title: Some("T".to_string()),
                    wait: Some(false),
                    ..copy_params()
                },
                "only with `recursive: true`",
            ),
            // Tree copy: a parent, no space or title, search and replace together.
            (
                ConfluenceCopyParams {
                    recursive: true,
                    ..copy_params()
                },
                "Give `parent_id`",
            ),
            (
                ConfluenceCopyParams {
                    recursive: true,
                    parent_id: parent(),
                    title: Some("T".to_string()),
                    ..copy_params()
                },
                "do not apply",
            ),
            (
                ConfluenceCopyParams {
                    recursive: true,
                    space_key: Some("ENG".to_string()),
                    ..copy_params()
                },
                "do not apply",
            ),
            (
                ConfluenceCopyParams {
                    recursive: true,
                    parent_id: parent(),
                    title_search: Some("a".to_string()),
                    ..copy_params()
                },
                "both `title_search` and `title_replace`",
            ),
        ];
        for (params, expected) in cases {
            let error = run_confluence_copy(
                &phase2d_mock_api(&server),
                &params,
                None,
                &TaskCall::default(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(error.to_string().contains("Nothing was copied"), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Mounts a tree copy of page 12345 under page 456 with `title_options`
    /// that starts task 777, and the task answering `task` (when given).
    async fn mount_tree_copy(
        server: &wiremock::MockServer,
        title_options: serde_json::Value,
        task: Option<serde_json::Value>,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/pagehierarchy/copy",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "destinationPageId": "456",
                "copyAttachments": true,
                "copyPermissions": false,
                "copyProperties": true,
                "copyLabels": true,
                "copyCustomContents": false,
                "titleOptions": title_options
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(202)
                    .set_body_json(serde_json::json!({"id": "777"})),
            )
            .expect(1)
            .mount(server)
            .await;
        if let Some(task) = task {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(task))
                .mount(server)
                .await;
        }
    }

    /// Tree copy parameters for page 12345 under page 456.
    fn tree_params() -> ConfluenceCopyParams {
        ConfluenceCopyParams {
            recursive: true,
            parent_id: Some("456".to_string()),
            title_prefix: Some("Copy ".to_string()),
            title_search: Some("Draft".to_string()),
            title_replace: Some(String::new()),
            ..copy_params()
        }
    }

    #[tokio::test]
    async fn run_confluence_copy_waits_for_a_tree_copy() {
        let server = wiremock::MockServer::start().await;
        mount_tree_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": ""}),
            Some(serde_json::json!({
                "id": "777", "finished": true, "successful": true, "percentageComplete": 100,
                "additionalDetails": {"destinationId": "900", "totalPageNeedToCopy": 3}
            })),
        )
        .await;

        let yaml = run_confluence_copy(
            &phase2d_mock_api(&server),
            &tree_params(),
            FAST_WAIT,
            &TaskCall::default(),
        )
        .await
        .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["task_id"].as_str(), Some("777"), "{yaml}");
        assert_eq!(
            value["task"]["destination_id"].as_str(),
            Some("900"),
            "{yaml}"
        );
        assert_eq!(value["task"]["pages_to_copy"].as_u64(), Some(3), "{yaml}");
        assert!(value.get("failure").is_none(), "{yaml}");
    }

    #[tokio::test]
    async fn a_cancelled_tree_copy_wait_returns_the_task_and_says_it_continues() {
        let server = wiremock::MockServer::start().await;
        mount_tree_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": ""}),
            Some(serde_json::json!({
                "id": "777", "finished": false, "successful": false, "percentageComplete": 10
            })),
        )
        .await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let call = TaskCall::with_token(cancel.clone());
        let api = phase2d_mock_api(&server);
        let params = tree_params();
        let wait = Some((
            std::time::Duration::from_millis(5),
            std::time::Duration::from_secs(30),
        ));
        let started = std::time::Instant::now();
        let (yaml, ()) = tokio::join!(run_confluence_copy(&api, &params, wait, &call), async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel.cancel();
        });
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let yaml = yaml.unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["task_id"].as_str(), Some("777"), "{yaml}");
        assert!(value.get("task").is_none(), "{yaml}");
        assert_eq!(
            value["failure"].as_str(),
            Some(
                "The request was cancelled, so jiraiya stopped waiting for the task. The task \
                 continues on Confluence: check it with `confluence_long_task_status` and the \
                 `task_id`."
            ),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn a_cancelled_copy_copies_nothing() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let call = TaskCall::with_token(cancel);
        let single = ConfluenceCopyParams {
            space_key: Some("ENG".to_string()),
            title: Some("Top".to_string()),
            ..copy_params()
        };
        for params in [single, tree_params()] {
            let err = run_confluence_copy(&phase2d_mock_api(&server), &params, FAST_WAIT, &call)
                .await
                .unwrap_err();
            let err = tool_error_or_cancelled(err);
            assert!(crate::mcp::cancel::is_cancelled_error(&err), "{err:?}");
        }
    }

    #[tokio::test]
    async fn run_confluence_copy_without_wait_returns_only_the_task() {
        let server = wiremock::MockServer::start().await;
        mount_tree_copy(&server, serde_json::json!({"prefix": "Copy "}), None).await;
        let params = ConfluenceCopyParams {
            title_search: None,
            title_replace: None,
            ..tree_params()
        };

        let yaml = run_confluence_copy(
            &phase2d_mock_api(&server),
            &params,
            None,
            &TaskCall::default(),
        )
        .await
        .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["task_id"].as_str(), Some("777"), "{yaml}");
        assert!(value.get("task").is_none(), "{yaml}");
        assert!(value.get("failure").is_none(), "{yaml}");
    }

    #[tokio::test]
    async fn run_confluence_copy_reports_a_failed_task_and_a_failed_wait() {
        let server = wiremock::MockServer::start().await;
        mount_tree_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": ""}),
            Some(serde_json::json!({
                "id": "777", "finished": true, "successful": false, "percentageComplete": 50,
                "errors": [{"translation": "Permission denied"}]
            })),
        )
        .await;
        let yaml = run_confluence_copy(
            &phase2d_mock_api(&server),
            &tree_params(),
            FAST_WAIT,
            &TaskCall::default(),
        )
        .await
        .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["task_id"].as_str(), Some("777"), "{yaml}");
        assert_eq!(
            value["failure"].as_str(),
            Some("Confluence task 777 failed: Permission denied"),
            "{yaml}"
        );

        // The task cannot be read: the result still names it.
        let server = wiremock::MockServer::start().await;
        mount_tree_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": ""}),
            None,
        )
        .await;
        let yaml = run_confluence_copy(
            &phase2d_mock_api(&server),
            &tree_params(),
            FAST_WAIT,
            &TaskCall::default(),
        )
        .await
        .unwrap();
        let value: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(value["task_id"].as_str(), Some("777"), "{yaml}");
        assert!(value.get("task").is_none(), "{yaml}");
        assert!(
            value["failure"]
                .as_str()
                .unwrap()
                .starts_with("The copy was started, but waiting for it failed: Failed to read"),
            "{yaml}"
        );
    }

    // ── search_users_yaml ──────────────────────────────────────────

    #[tokio::test]
    async fn search_users_yaml_returns_users() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"user": {"accountId": "abc", "displayName": "Alice", "email": "a@x.com"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = search_users_yaml(&phase2d_mock_client(&server.uri()), "alice", 25)
            .await
            .unwrap();
        assert!(yaml.contains("Alice"));
        assert!(yaml.contains("abc"));
    }

    #[tokio::test]
    async fn search_users_yaml_empty_results() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let yaml = search_users_yaml(&phase2d_mock_client(&server.uri()), "nobody", 10)
            .await
            .unwrap();
        assert!(yaml.contains("total: 0"));
    }

    #[tokio::test]
    async fn search_users_yaml_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let err = search_users_yaml(&phase2d_mock_client(&server.uri()), "alice", 25)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    // ── get_users_yaml ─────────────────────────────────────────────

    #[tokio::test]
    async fn get_users_yaml_resolves_record() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "000000000000000000000abc",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "000000000000000000000abc",
                    "accountType": "atlassian",
                    "displayName": "Alice"
                })),
            )
            .mount(&server)
            .await;
        let ids = vec!["000000000000000000000abc".to_string()];
        let yaml = get_users_yaml(&phase2d_mock_client(&server.uri()), &ids)
            .await
            .unwrap();
        assert!(yaml.contains("Alice"));
        assert!(yaml.contains("000000000000000000000abc"));
    }

    #[tokio::test]
    async fn get_users_yaml_stubs_unknown_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let ids = vec!["00000000000000000000dead".to_string()];
        let yaml = get_users_yaml(&phase2d_mock_client(&server.uri()), &ids)
            .await
            .unwrap();
        assert!(yaml.contains("account_id: 00000000000000000000dead"));
        assert!(yaml.contains("error:"));
    }

    // ── confluence_compare / confluence_compare_section ────────────

    async fn mount_compare_endpoints(server: &wiremock::MockServer) {
        mount_compare_endpoints_in(server, "pages").await;
    }

    /// [`mount_compare_endpoints`] for content 12 in the v2 `collection`.
    async fn mount_compare_endpoints_in(server: &wiremock::MockServer, collection: &str) {
        // Versions list (newest-first).
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{collection}/12/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "alice", "message": "v2", "minorEdit": false},
                        {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "bob", "message": "v1", "minorEdit": false},
                    ]
                })),
            )
            .mount(server)
            .await;

        // Page at version 1.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/{collection}/12")))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12",
                "title": "Page v1",
                "status": "current",
                "spaceId": "98",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Background"}]},{"type":"paragraph","content":[{"type":"text","text":"version 12"}]}]}"#}}
            })))
            .mount(server)
            .await;

        // Page at version 2.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/{collection}/12")))
            .and(wiremock::matchers::query_param("version", "2"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12",
                "title": "Page v2",
                "status": "current",
                "spaceId": "98",
                "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Background"}]},{"type":"paragraph","content":[{"type":"text","text":"version 14"}]}]}"#}}
            })))
            .mount(server)
            .await;

        // Space lookup.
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
    async fn fetch_compare_yaml_returns_yaml() {
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints(&server).await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let params = ConfluenceCompareParams {
            id: "12".to_string(),
            blog: false,
            from: None,
            to: None,
            detail: None,
            include: None,
            ignore_whitespace: None,
            min_change_chars: None,
            filter_sections: None,
            budget: None,
        };
        let yaml = fetch_compare_yaml(&api, &server.uri(), &params)
            .await
            .unwrap();
        assert!(yaml.contains("page:"));
        assert!(yaml.contains("/h2#background"));
        assert!(yaml.contains("number: 1"));
        assert!(yaml.contains("number: 2"));
    }

    /// Issue rust-works/jiraiya#491: a stored version's body has attributes the current one does
    /// not, which are not formatting changes, and `include` without `body`
    /// counts no body changes.
    #[tokio::test]
    async fn fetch_compare_yaml_of_a_stored_version_counts_only_what_include_shows() {
        use crate::test_support::{current_version_adf, stored_version_adf};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"number": 2}, {"number": 1}]})),
            )
            .mount(&server)
            .await;
        for (version, title, adf) in [
            (1, "Old title", stored_version_adf("Some text.")),
            (2, "New title", current_version_adf("Some revised text.")),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
                .and(wiremock::matchers::query_param(
                    "version",
                    version.to_string(),
                ))
                .and(wiremock::matchers::query_param(
                    "body-format",
                    "atlas_doc_format",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12",
                        "title": title,
                        "status": "current",
                        "spaceId": "98",
                        "version": {"number": version},
                        "body": {"atlas_doc_format": {"value": adf.to_string()}}
                    }),
                ))
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let params = |include: Option<&str>| ConfluenceCompareParams {
            id: "12".to_string(),
            blog: false,
            from: None,
            to: None,
            detail: Some("full".to_string()),
            include: include.map(str::to_string),
            ignore_whitespace: None,
            min_change_chars: None,
            filter_sections: None,
            budget: None,
        };

        let yaml = fetch_compare_yaml(&api, &server.uri(), &params(None))
            .await
            .unwrap();
        assert!(yaml.contains("total_changes: 2"), "{yaml}");
        assert!(yaml.contains("blocks_reformatted: 0"), "{yaml}");
        assert!(yaml.contains("paragraphs_modified: 1"), "{yaml}");
        assert!(!yaml.contains("__"), "{yaml}");

        let yaml = fetch_compare_yaml(&api, &server.uri(), &params(Some("title")))
            .await
            .unwrap();
        assert!(yaml.contains("total_changes: 0"), "{yaml}");
        assert!(yaml.contains("paragraphs_modified: 0"), "{yaml}");
        assert!(yaml.contains("chars_added: 0"), "{yaml}");
        assert!(yaml.contains("title_change:"), "{yaml}");
        assert!(!yaml.contains("sections:"), "{yaml}");
    }

    #[tokio::test]
    async fn fetch_compare_yaml_errors_name_the_from_and_to_parameters() {
        let params = |from: Option<&str>, to: Option<&str>| ConfluenceCompareParams {
            id: "12".to_string(),
            blog: false,
            from: from.map(str::to_string),
            to: to.map(str::to_string),
            detail: None,
            include: None,
            ignore_whitespace: None,
            min_change_chars: None,
            filter_sections: None,
            budget: None,
        };
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints(&server).await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        for (from, to, expected) in [
            (Some("v-5"), None, "Failed to resolve `from` \"v-5\""),
            (None, Some("garbage"), "Failed to resolve `to` \"garbage\""),
            (
                Some("2"),
                Some("2"),
                "`from` and `to` resolved to the same version (2); nothing to compare",
            ),
        ] {
            let err = fetch_compare_yaml(&api, &server.uri(), &params(from, to))
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn fetch_compare_yaml_invalid_detail_errors() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let params = ConfluenceCompareParams {
            id: "12".to_string(),
            blog: false,
            from: None,
            to: None,
            detail: Some("garbage".to_string()),
            include: None,
            ignore_whitespace: None,
            min_change_chars: None,
            filter_sections: None,
            budget: None,
        };
        let err = fetch_compare_yaml(&api, &server.uri(), &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid detail"));
    }

    #[tokio::test]
    async fn fetch_compare_section_text_invalid_format_errors() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        // We need a valid cursor first to get past the decode step.
        let cursor = crate::atlassian::diff_format::Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        }
        .encode()
        .unwrap();
        let err = fetch_compare_section_text(&api, &cursor, Some("nonsense"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid format"));
    }

    #[tokio::test]
    async fn fetch_compare_section_text_invalid_cursor_errors() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = fetch_compare_section_text(&api, "!!!", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid cursor"));
    }

    #[tokio::test]
    async fn fetch_compare_section_text_returns_unified() {
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints(&server).await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let cursor = crate::atlassian::diff_format::Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        }
        .encode()
        .unwrap();
        let text = fetch_compare_section_text(&api, &cursor, Some("unified"))
            .await
            .unwrap();
        assert!(text.contains("/h2#background"));
        assert!(text.contains("version 12"));
        assert!(text.contains("version 14"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_handler_success_via_mock() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints(&server).await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_compare(Parameters(ConfluenceCompareParams {
                id: "12".to_string(),
                blog: false,
                from: None,
                to: None,
                detail: None,
                include: None,
                ignore_whitespace: None,
                min_change_chars: None,
                filter_sections: None,
                budget: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// The paths of the requests `server` received.
    async fn request_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_of_a_blog_post_reads_the_blogposts_collection() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints_in(&server, "blogposts").await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_compare(Parameters(ConfluenceCompareParams {
                id: "12".to_string(),
                blog: true,
                from: None,
                to: None,
                detail: None,
                include: None,
                ignore_whitespace: None,
                min_change_chars: None,
                filter_sections: None,
                budget: None,
            }))
            .await
            .unwrap();
        let yaml = result.content[0].as_text().unwrap().text.clone();
        assert!(yaml.contains("content_type: blogpost"), "{yaml}");
        assert!(yaml.contains("viewpage.action?pageId=12"), "{yaml}");
        let paths = request_paths(&server).await;
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_section_follows_a_blog_cursor_to_the_blog_post() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints_in(&server, "blogposts").await;
        let _env = EnvGuard::set(&server.uri());

        let cursor = crate::atlassian::diff_format::Cursor {
            page_id: "12".to_string(),
            content_type: ConfluenceContentType::BlogPost,
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
        }
        .encode()
        .unwrap();
        let result = make_server()
            .confluence_compare_section(Parameters(ConfluenceCompareSectionParams {
                cursor,
                format: None,
            }))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(text.contains("version 14"), "{text}");
        let paths = request_paths(&server).await;
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_section_handler_success_via_mock() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_compare_endpoints(&server).await;
        let _env = EnvGuard::set(&server.uri());

        let cursor = crate::atlassian::diff_format::Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        }
        .encode()
        .unwrap();
        let result = make_server()
            .confluence_compare_section(Parameters(ConfluenceCompareSectionParams {
                cursor,
                format: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_handler_no_credentials_returns_tool_error() {
        let _lock = env_lock();
        clear_env();
        let result = make_server()
            .confluence_compare(Parameters(ConfluenceCompareParams {
                id: "12".to_string(),
                blog: false,
                from: None,
                to: None,
                detail: None,
                include: None,
                ignore_whitespace: None,
                min_change_chars: None,
                filter_sections: None,
                budget: None,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_compare_section_handler_no_credentials_returns_tool_error() {
        let _lock = env_lock();
        clear_env();
        let result = make_server()
            .confluence_compare_section(Parameters(ConfluenceCompareSectionParams {
                cursor: "irrelevant".to_string(),
                format: None,
            }))
            .await;
        assert!(result.is_err());
    }

    // ── dry_run (issue #1048) ───────────────────────────────────────────────
    //
    // Validation runs first, so malformed ADF errors without a request. Without
    // credentials a dry run still previews the input.

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_without_credentials_warns_and_previews() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("My Page".to_string()),
            content: Some("# Hello".to_string()),
            parent_id: Some("123".to_string()),
            format: None,
            unlink_media: false,
            dry_run: true,
        };
        let yaml = run_confluence_create(&params).await.unwrap();
        let (preview, warnings) = parse_with_warnings(&yaml);
        assert_eq!(warnings.len(), 1, "{yaml}");
        assert!(warnings[0].starts_with("the site was not read"), "{yaml}");
        assert_eq!(preview["dry_run"].as_bool(), Some(true), "{yaml}");
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("path: /wiki/api/v2/pages"));
        assert!(yaml.contains("spaceKey: ENG"));
        assert!(yaml.contains("My Page"));
        assert!(yaml.contains("parentId: '123'"));
        assert!(yaml.contains("atlas_doc_format"));
    }

    #[tokio::test]
    async fn run_confluence_create_dry_run_still_validates_adf() {
        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("Bad".to_string()),
            content: Some(
                ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::".to_string(),
            ),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: true,
        };
        let err = run_confluence_create(&params).await.unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"));
    }

    /// Runs a create dry run against a site whose space lookup returns
    /// `spaces`, and returns its result with the requests it made.
    async fn create_dry_run_against(
        spaces: serde_json::Value,
    ) -> (Result<String>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": spaces })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let params = ConfluenceCreateParams {
            content_path: None,
            document_path: None,
            document: None,
            space_key: Some("ENG".to_string()),
            title: Some("My Page".to_string()),
            content: Some("# Hello".to_string()),
            parent_id: None,
            format: None,
            unlink_media: false,
            dry_run: true,
        };
        let result = run_confluence_create(&params).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_looks_up_the_space() {
        let _lock = env_lock();
        let (result, requests) =
            create_dry_run_against(serde_json::json!([{"id": "98765", "key": "ENG", "name": "E"}]))
                .await;
        let yaml = result.unwrap();
        assert!(yaml.starts_with("dry_run: true"), "{yaml}");
        assert!(yaml.contains("spaceId: '98765'"), "{yaml}");
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        assert_eq!(requests[1].url.path(), "/wiki/api/v2/spaces/98765/pages");
        assert_eq!(
            requests[1].url.query(),
            Some("title=My%20Page&status=current,archived")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_rejects_a_missing_space() {
        let _lock = env_lock();
        let (result, requests) = create_dry_run_against(serde_json::json!([])).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Space with key \"ENG\" not found"
        );
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_lists_every_warning_in_one_yaml_document() {
        // Issue #340: an override and the unread site each made a `warning:`
        // line, which together were not YAML.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let doc = "---\ntype: confluence\ntitle: 'Plan: #1, \"draft\"'\nspace_key: 'OLD: #2'\n\
                   ---\n\nBody\n";
        let mut params = confluence_create_doc_params(doc, Some("ENG"));
        params.title = Some("It's: #3".to_string());
        params.dry_run = true;
        let yaml = run_confluence_create(&params).await.unwrap();
        let (preview, warnings) = parse_with_warnings(&yaml);
        assert_eq!(
            warnings[..2],
            [
                "frontmatter `space_key` (\"OLD: #2\") was overridden by an explicit `space_key` \
                 argument (\"ENG\")",
                "frontmatter `title` (\"Plan: #1, \"draft\"\") was overridden by an explicit \
                 `title` argument (\"It's: #3\")",
            ],
            "{yaml}"
        );
        assert_eq!(warnings.len(), 3, "{yaml}");
        assert!(warnings[2].starts_with("the site was not read ("), "{yaml}");
        assert_eq!(preview["method"].as_str(), Some("POST"), "{yaml}");
        assert_eq!(preview["body"]["spaceKey"].as_str(), Some("ENG"), "{yaml}");
        assert_eq!(
            preview["body"]["title"].as_str(),
            Some("It's: #3"),
            "{yaml}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_dry_run_without_credentials_lists_its_warnings_as_yaml() {
        // Issue #340: the unread page and each changed link made a `warning:`
        // line; a link text with `: `, `#` or quotes broke the YAML further.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let content = "See [a: \"b\" # c](tel:+1555) and [it's](tel:+1666).";
        let yaml = run_confluence_write("12345", content, ContentFormat::Jfm, false, false, true)
            .await
            .unwrap();
        let (preview, warnings) = parse_with_warnings(&yaml);
        assert_eq!(warnings.len(), 3, "{yaml}");
        assert!(warnings[0].starts_with("the page was not read ("), "{yaml}");
        assert!(
            warnings[0].ends_with("; only the input was checked"),
            "{yaml}"
        );
        assert!(
            warnings[1].contains("the link \"a: \"b\" # c\" as `#`"),
            "{yaml}"
        );
        assert!(warnings[2].contains("the link \"it's\""), "{yaml}");
        assert_eq!(preview["method"].as_str(), Some("PUT"), "{yaml}");
        assert_eq!(preview["outcome"].as_str(), Some(UNKNOWN_VERDICT), "{yaml}");
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/api/v2/pages/12345"),
            "{yaml}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_dry_run_warns_of_delimiters_left_as_text() {
        // Issue #564: bold which a space inside stops is listed with the dry
        // run's other warnings.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let content = "**Note: **text";
        let (yaml, converted) = crate::atlassian::warnings::collect(run_confluence_write(
            "12345",
            content,
            ContentFormat::Jfm,
            false,
            false,
            true,
        ))
        .await;
        let yaml = yaml.unwrap();
        let (_, listed) = parse_with_warnings(&yaml);
        let literal = "Left `**` as text in `**Note: **text`";
        assert!(
            converted
                .iter()
                .chain(&listed)
                .any(|warning| warning.starts_with(literal)),
            "{converted:?} {yaml}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_create_dry_run_from_document_previews_without_credentials() {
        // Document-mode dry-run resolves the JFM frontmatter and previews the
        // create even when the space cannot be looked up.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let doc = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Doc Title\nspace_key: ENG\n---\n\nBody\n";
        let params = ConfluenceCreateParams {
            dry_run: true,
            ..confluence_create_doc_params(doc, None)
        };
        let yaml = run_confluence_create(&params).await.unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("path: /wiki/api/v2/pages"));
        assert!(yaml.contains("spaceKey: ENG"));
        assert!(yaml.contains("Doc Title"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_write_dry_run_returns_the_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mock_page(&server, "12345").await;
        let _env = EnvGuard::set(&server.uri());

        let yaml = run_confluence_write("12345", "# Hello", ContentFormat::Jfm, false, false, true)
            .await
            .unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: PUT"));
        assert!(yaml.contains("path: /wiki/api/v2/pages/12345"));
        assert!(yaml.contains("title: Mock Page"));
        assert!(yaml.contains("atlas_doc_format"));
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let outcome = parsed["outcome"].as_str().unwrap();
        assert!(outcome.starts_with("would update v"), "{yaml}");
    }

    #[tokio::test]
    async fn run_confluence_write_dry_run_still_validates_adf() {
        let bad_jfm = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        let err = run_confluence_write("12345", bad_jfm, ContentFormat::Jfm, false, false, true)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.starts_with(INVALID_VERDICT), "{err}");
        assert!(err.contains("invalid ADF nesting"), "{err}");
    }

    #[test]
    fn confluence_write_dry_run_preview_without_a_page_marks_the_title_unknown() {
        let yaml = confluence_write_dry_run_preview(
            UNKNOWN_VERDICT.to_string(),
            ConfluenceContentType::Page,
            "12345",
            None,
            PageStatus::Draft,
            None,
            None,
            &ValidatedAdfDocument::empty(),
            None,
        )
        .unwrap();
        assert!(yaml.contains("<current title kept at send time>"));
    }

    // ── comment audit / reanchor (issue #1092) ──────────────────────

    /// Mounts the inline-comments listing for page `id` with one comment
    /// `ic1` bearing marker `aaa` and original selection "old".
    async fn mock_inline_comment_ic1(server: &wiremock::MockServer, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/inline-comments"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                         "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                    ]
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn audit_comments_yaml_reports_drift() {
        let server = wiremock::MockServer::start().await;
        // The page body does not bear marker "aaa" → the mark was lost.
        mock_page_with_anchor(&server, "12345", "some page text").await;
        mock_inline_comment_ic1(&server, "12345").await;

        let yaml = audit_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
        )
        .await
        .unwrap();
        assert!(yaml.contains("ic1"), "got: {yaml}");
        assert!(yaml.contains("mark_lost"), "got: {yaml}");
    }

    #[tokio::test]
    async fn audit_comments_yaml_reports_an_empty_marker_as_unanchored() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "some page text").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                         "properties": {"inlineMarkerRef": "", "inlineOriginalSelection": "old"}}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let yaml = audit_comments_yaml(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
        )
        .await
        .unwrap();
        assert!(yaml.contains("status: unanchored"), "got: {yaml}");
        assert!(!yaml.contains("marker_ref"), "got: {yaml}");
    }

    #[tokio::test]
    async fn reanchor_comment_result_dry_run_returns_yaml_without_put() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "fresh anchor").await;
        mock_inline_comment_ic1(&server, "12345").await;
        // No PUT mounted: a write attempt would fail the test with a 404.

        let yaml = reanchor_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "fresh anchor",
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("dry_run: true"), "got: {yaml}");
        assert!(yaml.contains("fresh anchor"), "got: {yaml}");
    }

    #[tokio::test]
    async fn reanchor_comment_result_refuses_unpublished_editor_changes_unless_asked() {
        // Issue #485.
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            mock_page_with_anchor(&server, "12345", "fresh anchor").await;
            mock_inline_comment_ic1(&server, "12345").await;
            crate::test_support::mount_editor_draft(
                &server,
                "pages",
                "12345",
                "Unpublished title",
                &crate::test_support::paragraph_body("fresh anchor"),
            )
            .await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                )
                .mount(&server)
                .await;
            let reanchor = |overwrite| {
                let api = phase2d_mock_api(&server);
                async move {
                    reanchor_comment_result(
                        &api,
                        ConfluenceContentType::Page,
                        "12345",
                        "ic1",
                        "fresh anchor",
                        None,
                        overwrite,
                        dry_run,
                    )
                    .await
                }
            };
            let error = reanchor(false).await.unwrap_err().to_string();
            assert!(
                error.ends_with("To write it anyway, set `overwrite_editor_draft: true`"),
                "dry run {dry_run}: {error}"
            );
            assert!(crate::test_support::put_bodies(&server).await.is_empty());

            let yaml = reanchor(true).await.unwrap();
            assert!(yaml.contains("warnings:"), "{yaml}");
            assert!(yaml.contains("Unpublished title"), "{yaml}");
            assert_eq!(
                crate::test_support::put_bodies(&server).await.len(),
                usize::from(!dry_run)
            );
        }
    }

    #[tokio::test]
    async fn reanchor_comment_result_writes_page() {
        let server = wiremock::MockServer::start().await;
        mock_page_with_anchor(&server, "12345", "fresh anchor").await;
        mock_inline_comment_ic1(&server, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let yaml = reanchor_comment_result(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            "ic1",
            "fresh anchor",
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(yaml.contains("dry_run: false"), "got: {yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_audit_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page_with_anchor(&srv, "12345", "some page text").await;
        mock_inline_comment_ic1(&srv, "12345").await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_comment_audit(Parameters(ConfluenceCommentAuditParams {
                id: "12345".to_string(),
                blog: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// Mounts blog post 777, whose body is `text`, its space, and inline
    /// comment `ic1` on marker `aaa`.
    async fn mock_blog_post_with_comment(server: &wiremock::MockServer, text: &str) {
        let adf_value = format!(
            "{{\"version\":1,\"type\":\"doc\",\"content\":[{{\"type\":\"paragraph\",\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}]}}",
            serde_json::Value::String(text.to_string())
        );
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": adf_value}}
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "ic1", "version": {"authorId": "a", "createdAt": "t"},
                         "properties": {"inlineMarkerRef": "aaa", "inlineOriginalSelection": "old"}}
                    ]
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_audit_of_a_blog_post_reads_the_blog_post() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_blog_post_with_comment(&srv, "some text").await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_comment_audit(Parameters(ConfluenceCommentAuditParams {
                id: "777".to_string(),
                blog: true,
            }))
            .await
            .unwrap();
        let yaml = result.content[0].as_text().unwrap().text.clone();
        assert!(yaml.contains("comment_id: ic1"), "{yaml}");
        assert!(yaml.contains("mark_lost"), "{yaml}");
        let paths = request_paths(&srv).await;
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_reanchor_of_a_blog_post_puts_the_blog_post() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_blog_post_with_comment(&srv, "fresh anchor").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_comment_reanchor(Parameters(ConfluenceCommentReanchorParams {
                id: "777".to_string(),
                blog: true,
                comment_id: "ic1".to_string(),
                anchor_text: "fresh anchor".to_string(),
                match_index: None,
                overwrite_editor_draft: false,
                dry_run: false,
            }))
            .await
            .unwrap();
        let yaml = result.content[0].as_text().unwrap().text.clone();
        assert!(yaml.contains("dry_run: false"), "{yaml}");
        let paths = request_paths(&srv).await;
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_audit_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_comment_audit(Parameters(ConfluenceCommentAuditParams {
                id: "12345".to_string(),
                blog: false,
            }))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_reanchor_handler_success_via_mock() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page_with_anchor(&srv, "12345", "fresh anchor").await;
        mock_inline_comment_ic1(&srv, "12345").await;
        let _env = EnvGuard::set(&srv.uri());

        let server = make_server();
        let result = server
            .confluence_comment_reanchor(Parameters(ConfluenceCommentReanchorParams {
                id: "12345".to_string(),
                blog: false,
                comment_id: "ic1".to_string(),
                anchor_text: "fresh anchor".to_string(),
                match_index: None,
                overwrite_editor_draft: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_reanchor_handler_error_path_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        let result = server
            .confluence_comment_reanchor(Parameters(ConfluenceCommentReanchorParams {
                id: "12345".to_string(),
                blog: false,
                comment_id: "ic1".to_string(),
                anchor_text: "fresh anchor".to_string(),
                match_index: None,
                overwrite_editor_draft: false,
                dry_run: true,
            }))
            .await;
        assert!(result.is_err());
    }

    // ── run_confluence_read at a pinned version ─────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_read_at_specific_version() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("version", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Mock Page v2",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 2},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Version two body\"}]}]}"
                    }}
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let out = run_confluence_read("12345", ContentFormat::Jfm, None, Some(2))
            .await
            .unwrap();
        assert!(out.contains("Version two body"), "got: {out}");
    }

    // ── #[tool] handler wrappers (create_client boundary) ──────────
    //
    // The result-helpers above are unit-tested directly; these drive the thin
    // `#[tool]` wrappers end-to-end through `create_client()` (env + wiremock).

    fn comment_get_mock(segment: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{segment}/555"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{}"}}
                })),
            )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_edit_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        comment_get_mock("footer-comments").mount(&srv).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_comment_edit(Parameters(ConfluenceCommentEditParams {
                format: None,
                expected_version: None,
                comment_id: "555".to_string(),
                kind: "footer".to_string(),
                content: Some("revised".to_string()),
                content_path: None,
                unlink_media: false,
                page_id: None,
                upload_images: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_delete_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_thread(&srv, "inline", "555", &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_comment_delete(Parameters(ConfluenceCommentDeleteParams {
                dry_run: false,
                comment_id: "555".to_string(),
                kind: "inline".to_string(),
                orphan_replies: false,
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_resolve_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        comment_get_mock("inline-comments").mount(&srv).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_comment_resolve(Parameters(ConfluenceCommentResolveParams {
                comment_id: "555".to_string(),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_comment_reopen_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        comment_get_mock("inline-comments").mount(&srv).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_comment_reopen(Parameters(ConfluenceCommentResolveParams {
                comment_id: "555".to_string(),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_copy_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "999"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_copy(Parameters(ConfluenceCopyParams {
                page_id: "12345".to_string(),
                parent_id: Some("67890".to_string()),
                title: Some("Copy".to_string()),
                ..ConfluenceCopyParams::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_long_task_status_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "finished": false, "percentageComplete": 20}),
            ))
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_long_task_status(Parameters(ConfluenceLongTaskStatusParams {
                task_id: "777".to_string(),
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = format!("{:?}", result.content);
        assert!(text.contains("percentage_complete: 20"), "{text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_update_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "x.txt", "version": {"number": 3}
                })),
            )
            .mount(&srv)
            .await;
        crate::test_support::mount_attachment_on_page(&srv, "att-1", "12345", "x.txt").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        std::fs::write(&path, b"new bytes").unwrap();
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_attachment_update(Parameters(ConfluenceAttachmentUpdateParams {
                page_id: "12345".to_string(),
                attachment_id: "att-1".to_string(),
                file_path: path.to_string_lossy().into_owned(),
                filename: None,
                comment: None,
                minor_edit: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    fn watch_mock(method: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
    }

    /// rust-works/jiraiya#768: the tool lists a page's watchers and its
    /// space's, and keeps email addresses only when asked.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_list_handler_lists_watchers() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        for listing in ["child-created", "created"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/rest/api/content/12345/notification/{listing}"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "results": [{"watcher": {
                            "accountId": "acc-1",
                            "displayName": "Ada",
                            "email": "ada@example.com"
                        }}]
                    }),
                ))
                .mount(&srv)
                .await;
        }
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();
        let list = |params| server.confluence_watcher_list(Parameters(params));

        let result = list(ConfluenceWatcherListParams {
            content_id: Some("12345".to_string()),
            include_space: true,
            ..ConfluenceWatcherListParams::default()
        })
        .await
        .unwrap();
        assert_eq!(
            result_text(&result),
            "---\ntotal: 2\nwatchers:\n  - account_id: acc-1\n    display_name: Ada\n    \
             watches: page\n  - account_id: acc-1\n    display_name: Ada\n    watches: space"
        );

        // `offset` leaves out what an earlier answer held, and `total` still
        // counts it.
        for (offset, rest) in [
            (
                1,
                "---\ntotal: 2\nwatchers:\n  - account_id: acc-1\n    display_name: Ada\n    \
                 watches: space",
            ),
            (7, "---\ntotal: 2\nwatchers: []"),
        ] {
            let result = list(ConfluenceWatcherListParams {
                content_id: Some("12345".to_string()),
                include_space: true,
                offset,
                ..ConfluenceWatcherListParams::default()
            })
            .await
            .unwrap();
            assert_eq!(result_text(&result), rest);
        }

        let result = list(ConfluenceWatcherListParams {
            content_id: Some("12345".to_string()),
            include_email: true,
            ..ConfluenceWatcherListParams::default()
        })
        .await
        .unwrap();
        assert!(result_text(&result).contains("email: ada@example.com"));

        let err = list(ConfluenceWatcherListParams::default())
            .await
            .unwrap_err();
        assert!(err.message.contains("exactly one"), "{err:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_status_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        watch_mock("GET").mount(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_watcher_status(Parameters(ConfluenceWatchParams {
                content_id: Some("12345".to_string()),
                ..ConfluenceWatchParams::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_add_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        watch_mock("POST").mount(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_watcher_add(Parameters(ConfluenceWatchParams {
                content_id: Some("12345".to_string()),
                account_id: Some("0000000000000000000acc01".to_string()),
                ..ConfluenceWatchParams::default()
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_remove_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        watch_mock("DELETE").mount(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_watcher_remove(Parameters(ConfluenceWatcherRemoveParams {
                dry_run: false,
                watch: ConfluenceWatchParams {
                    content_id: Some("12345".to_string()),
                    ..ConfluenceWatchParams::default()
                },
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    /// A mock of the watch endpoint `path` for `method`, expected `times`.
    fn target_watch_mock(method: &str, path: &str, times: u64) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(path))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .expect(times)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_tools_watch_a_space_and_a_label() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let space = "/wiki/rest/api/user/watch/space/ENG";
        let label = "/wiki/rest/api/user/watch/label/release-notes";
        for method in ["GET", "POST", "DELETE"] {
            target_watch_mock(method, space, 1).mount(&srv).await;
            target_watch_mock(method, label, 1).mount(&srv).await;
        }
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();
        let targets = [
            ConfluenceWatchParams {
                space: Some("ENG".to_string()),
                ..ConfluenceWatchParams::default()
            },
            ConfluenceWatchParams {
                label: Some("release-notes".to_string()),
                ..ConfluenceWatchParams::default()
            },
        ];
        for params in targets {
            let status = server
                .confluence_watcher_status(Parameters(ConfluenceWatchParams {
                    space: params.space.clone(),
                    label: params.label.clone(),
                    ..ConfluenceWatchParams::default()
                }))
                .await
                .unwrap();
            assert_eq!(result_text(&status), "---\nwatching: true");
            let added = server
                .confluence_watcher_add(Parameters(ConfluenceWatchParams {
                    space: params.space.clone(),
                    label: params.label.clone(),
                    ..ConfluenceWatchParams::default()
                }))
                .await
                .unwrap();
            assert_eq!(result_text(&added), "---\nwatching: true");
            let removed = server
                .confluence_watcher_remove(Parameters(ConfluenceWatcherRemoveParams {
                    dry_run: false,
                    watch: params,
                    confirm: true,
                }))
                .await
                .unwrap();
            assert_eq!(result_text(&removed), "---\nwatching: false");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_watcher_tools_need_exactly_one_target() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();
        let two = || ConfluenceWatchParams {
            content_id: Some("12345".to_string()),
            space: Some("ENG".to_string()),
            ..ConfluenceWatchParams::default()
        };
        let errors = [
            server
                .confluence_watcher_status(Parameters(ConfluenceWatchParams::default()))
                .await
                .unwrap_err(),
            server
                .confluence_watcher_add(Parameters(two()))
                .await
                .unwrap_err(),
            server
                .confluence_watcher_remove(Parameters(ConfluenceWatcherRemoveParams {
                    dry_run: false,
                    watch: two(),
                    confirm: true,
                }))
                .await
                .unwrap_err(),
        ];
        for error in errors {
            assert!(error.message.contains("exactly one"), "{}", error.message);
        }
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn confluence_watcher_remove_params_take_a_flat_object() {
        let params: ConfluenceWatcherRemoveParams = serde_json::from_value(serde_json::json!({
            "space": "ENG", "account_id": "acc-1", "confirm": true
        }))
        .unwrap();
        assert_eq!(params.watch.space.as_deref(), Some("ENG"));
        assert_eq!(params.watch.account_id.as_deref(), Some("acc-1"));
        assert!(params.confirm);
        let schema =
            serde_json::to_value(schemars::schema_for!(ConfluenceWatcherRemoveParams)).unwrap();
        for property in ["content_id", "space", "label", "account_id", "confirm"] {
            assert!(
                schema["properties"].get(property).is_some(),
                "{property} missing from {schema}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_get_handler_returns_the_space() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .and(wiremock::matchers::query_param(
                "include-operations",
                "true",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "123456", "key": "ENG", "name": "Engineering",
                    "type": "global", "status": "current",
                    "authorId": "acc-author-1",
                    "labels": {"results": [], "meta": {"hasMore": false}},
                    "operations": {
                        "results": [{"operation": "create", "targetType": "page"}],
                        "meta": {"hasMore": false}
                    }
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_space_get(Parameters(ConfluenceSpaceGetParams {
                space: "123456".to_string(),
            }))
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("key: ENG"), "{text}");
        assert!(text.contains("authorId: acc-author-1"), "{text}");
        assert!(
            text.contains("operations:\n  - operation: create\n    targetType: page"),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_space_get_handler_maps_errors() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let error = make_server()
            .confluence_space_get(Parameters(ConfluenceSpaceGetParams {
                space: "123456".to_string(),
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("404"), "{}", error.message);
    }

    /// One page restricted for viewing to one user, under a folder that
    /// restricts viewing to a group.
    async fn mount_restricted_tree(srv: &wiremock::MockServer) {
        let list = |results: serde_json::Value| serde_json::json!({"results": results});
        for (id, content_type, users, groups) in [
            (
                "12345",
                "page",
                serde_json::json!([{
                    "accountId": "acc-1",
                    "displayName": "Ada",
                    "email": "ada@example.com"
                }]),
                serde_json::json!([]),
            ),
            (
                "9",
                "folder",
                serde_json::json!([]),
                serde_json::json!([{"id": "g-1", "name": "devs"}]),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/rest/api/content/{id}/restriction"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(list(
                    serde_json::json!([{
                        "operation": "read",
                        "restrictions": {"user": list(users), "group": list(groups)},
                        "content": {"type": content_type, "title": format!("Title {id}")}
                    }]),
                )))
                .mount(srv)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(list(serde_json::json!([{"id": "9", "type": "folder"}]))),
            )
            .mount(srv)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_get_handler_returns_no_email() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_restricted_tree(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_restriction_get(Parameters(
                serde_json::from_value(serde_json::json!({"content_id": "12345"})).unwrap(),
            ))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = result_text(&result);
        assert!(text.contains("account_id: acc-1"), "{text}");
        assert!(text.contains("display_name: Ada"), "{text}");
        assert!(!text.contains("ada@example.com"), "{text}");
        assert!(!text.contains("inherited"), "{text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_get_handler_returns_inherited_and_email_when_asked() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_restricted_tree(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_restriction_get(Parameters(ConfluenceRestrictionGetParams {
                content_id: "12345".to_string(),
                inherited: true,
                include_email: true,
            }))
            .await
            .unwrap();
        let value: serde_json::Value = serde_norway::from_str(&result_text(&result)).unwrap();
        assert_eq!(
            value["restrictions"][0]["users"][0]["email"],
            "ada@example.com"
        );
        assert_eq!(
            value["inherited"],
            serde_json::json!([{
                "id": "9",
                "type": "folder",
                "title": "Title 9",
                "users": [],
                "groups": [{"id": "g-1", "name": "devs"}]
            }])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_get_handler_maps_errors() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let error = make_server()
            .confluence_restriction_get(Parameters(ConfluenceRestrictionGetParams {
                content_id: "12345".to_string(),
                inherited: false,
                include_email: false,
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("404"), "{}", error.message);
    }

    /// A site where the caller is `0000000000000000000acc01` and content
    /// `12345` is a page with these view and edit users, which accepts every
    /// grant.
    async fn grant_site(view: &[&str], edit: &[&str]) -> wiremock::MockServer {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user/current"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"accountId": "0000000000000000000acc01", "displayName": "Me"}),
            ))
            .mount(&srv)
            .await;
        let entry = |operation: &str, ids: &[&str]| {
            let users: Vec<_> = ids
                .iter()
                .map(|id| serde_json::json!({"accountId": id}))
                .collect();
            serde_json::json!({
                "operation": operation,
                "restrictions": {"user": {"results": users}, "group": {"results": []}},
                "content": {"type": "page"}
            })
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [entry("read", view), entry("update", edit)]}),
            ))
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&srv)
            .await;
        srv
    }

    fn grant_params(operation: &str, dry_run: bool) -> ConfluenceRestrictionSubjectParams {
        ConfluenceRestrictionSubjectParams {
            content_id: "12345".to_string(),
            operation: operation.to_string(),
            account_id: Some("0000000000000000000acc01".to_string()),
            group: None,
            dry_run,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_grant_handler_success() {
        let _lock = env_lock();
        let srv = grant_site(&[], &[]).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_restriction_grant(Parameters(grant_params("update", false)))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(text_content(&result), "---\nstatus: ok");
        assert_eq!(crate::test_support::writes_sent(&srv).await.len(), 1);
    }

    /// rust-works/jiraiya#805: restricting viewing to the caller keeps the
    /// caller editing, and the dry run says so.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_grant_handler_keeps_the_caller_editing() {
        let _lock = env_lock();
        let srv = grant_site(&[], &[]).await;
        let _env = EnvGuard::set(&srv.uri());
        let at = "/wiki/rest/api/content/12345/restriction/byOperation";
        let query = "user?accountId=0000000000000000000acc01";

        let preview = make_server()
            .confluence_restriction_grant(Parameters(grant_params("read", true)))
            .await
            .unwrap();
        assert_eq!(
            serde_norway::from_str::<serde_json::Value>(&text_content(&preview)).unwrap(),
            serde_json::json!({
                "dry_run": true,
                "outcome": "The read restriction on page 12345 would be granted to user \
                            0000000000000000000acc01: you are granted update too, so that you can \
                            still edit.",
                "requests": [
                    {"method": "PUT", "path": format!("{at}/update/{query}")},
                    {"method": "PUT", "path": format!("{at}/read/{query}")},
                ]
            })
        );
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());

        let result = make_server()
            .confluence_restriction_grant(Parameters(grant_params("read", false)))
            .await
            .unwrap();
        assert_eq!(
            text_content(&result),
            "---\nmessage: You were granted update too.\nstatus: ok"
        );
        assert_eq!(crate::test_support::writes_sent(&srv).await.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_grant_handler_sends_nothing_already_there() {
        let _lock = env_lock();
        let srv = grant_site(&["0000000000000000000acc01"], &[]).await;
        let _env = EnvGuard::set(&srv.uri());
        for (dry_run, outcome) in [(true, "would be granted"), (false, "was granted")] {
            let result = make_server()
                .confluence_restriction_grant(Parameters(grant_params("read", dry_run)))
                .await
                .unwrap();
            let said: serde_json::Value = serde_norway::from_str(&text_content(&result)).unwrap();
            assert_eq!(said["changed"], false, "{said}");
            let message = said[if dry_run { "outcome" } else { "message" }]
                .as_str()
                .unwrap();
            assert_eq!(
                message,
                format!(
                    "Page 12345 already has the read restriction for user \
                     0000000000000000000acc01; nothing {outcome}."
                )
            );
        }
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_restriction_grant_sends_nothing() {
        let _lock = env_lock();
        let srv = grant_site(&[], &[]).await;
        let _env = EnvGuard::set(&srv.uri());
        let error = crate::atlassian::interrupt::scope(
            crate::atlassian::interrupt::test_support::cancelled(),
            make_server().confluence_restriction_grant(Parameters(grant_params("read", false))),
        )
        .await
        .unwrap_err();
        assert!(crate::mcp::cancel::is_cancelled_error(&error), "{error:?}");
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());
    }

    /// The text a tool returned.
    fn text_content(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    /// Answers a group search for `devs` with that one group.
    async fn mount_devs_group(srv: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", "devs"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "g-1", "name": "devs", "type": "group"}]
                })),
            )
            .expect(1)
            .mount(srv)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_grant_handler_resolves_a_group_name() {
        let _lock = env_lock();
        let srv = grant_site(&[], &["0000000000000000000acc01"]).await;
        mount_devs_group(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_restriction_grant(Parameters(ConfluenceRestrictionSubjectParams {
                content_id: "12345".to_string(),
                operation: "update".to_string(),
                account_id: None,
                group: Some("devs".to_string()),
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(
            text_content(&result),
            "---\ngroup:\n  id: g-1\n  name: devs\nstatus: ok"
        );
        let writes: Vec<_> = crate::test_support::writes_sent(&srv).await;
        assert_eq!(writes.len(), 1, "{writes:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restriction_revoke_handler_success() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_devs_group(&srv).await;
        crate::test_support::mount_content_restrictions(
            &srv,
            "12345",
            "page",
            (&[], &[("g-1", "devs")]),
            (&[], &[]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/g-1",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_restriction_revoke(Parameters(ConfluenceRestrictionRevokeParams {
                dry_run: false,
                content_id: "12345".to_string(),
                operation: "read".to_string(),
                account_id: None,
                group: Some("devs".to_string()),
                confirm: true,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(
            text_content(&result),
            "---\ngroup:\n  id: g-1\n  name: devs\nstatus: ok"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_group_search_handler_lists_groups() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", "dev"))
            .and(wiremock::matchers::query_param("limit", "26"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "g-1", "name": "devs", "type": "group"}]
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", ""))
            .and(wiremock::matchers::query_param("limit", "200"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_group_search(Parameters(ConfluenceGroupSearchParams {
                query: Some("dev".to_string()),
                limit: None,
            }))
            .await
            .unwrap();
        assert_eq!(
            text_content(&result),
            "---\ngroups:\n  - id: g-1\n    name: devs\ntotal: 1\nhas_more: false"
        );
        let result = make_server()
            .confluence_group_search(Parameters(ConfluenceGroupSearchParams {
                query: None,
                limit: Some(0),
            }))
            .await
            .unwrap();
        assert_eq!(
            text_content(&result),
            "---\ngroups: []\ntotal: 0\nhas_more: false"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_without_output_dir_leaves_the_files_it_reports() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Root", "status": "current", "spaceId": "1"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/wiki/api/v2/pages/12345/direct-children",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
        )
        .mount(&srv)
        .await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: None,
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap();

        let yaml = serde_json::to_value(&result.content).unwrap()[0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let summary: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        let dir = std::path::PathBuf::from(summary["output_dir"].as_str().unwrap());
        let page = dir.join(summary["pages"][0]["path"].as_str().unwrap());
        assert!(page.is_file(), "{yaml}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A `~` `output_dir` downloads under the home directory, the summary
    /// reports the absolute directory, and a second download still backs up
    /// the files it replaces by default.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_expands_a_tilde_output_dir_and_keeps_backups() {
        let home = crate::test_support::HomeGuard::new();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Root", "status": "current", "spaceId": "1"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/wiki/api/v2/pages/12345/direct-children",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
        )
        .mount(&srv)
        .await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();
        let download = || {
            server.confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: Some("~/pages".to_string()),
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
        };

        let result = download().await.unwrap();
        let summary: serde_norway::Value = serde_norway::from_str(&text_content(&result)).unwrap();
        let dir = home.path().join("pages");
        assert_eq!(summary["output_dir"].as_str(), dir.to_str());
        let page = dir.join(summary["pages"][0]["path"].as_str().unwrap());
        assert!(page.is_file(), "{summary:?}");
        assert!(!dir.join(".backups").exists());

        download().await.unwrap();
        assert!(dir.join(".backups").is_dir());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_download_keeps_the_temp_dir_it_reports_a_failure_in() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Root", "status": "current", "spaceId": "1"
                })),
            )
            .mount(&srv)
            .await;
        // The children listing is left unmocked, so it fails.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let error = make_server()
            .confluence_download(Parameters(ConfluenceDownloadParams {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: None,
                title_filter: None,
                concurrency: None,
                max_depth: None,
                format: None,
                include_attachments: None,
                on_conflict: None,
                resume: false,
            }))
            .await
            .unwrap_err();

        let message = error.message.to_string();
        assert!(message.contains("could not be listed"), "{message}");
        let log = message
            .split("See ")
            .nth(1)
            .and_then(|rest| rest.split(" for each failure").next())
            .unwrap();
        assert!(std::path::Path::new(log).exists(), "{message}");
        std::fs::remove_dir_all(std::path::Path::new(log).parent().unwrap()).unwrap();
    }

    /// The refusal of a page delete without `confirm` says where the page's
    /// children go and how to see where; a blog post's has none to say.
    #[tokio::test(flavor = "current_thread")]
    async fn a_page_delete_without_confirm_says_its_children_move_up() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let options = DeleteOptions {
            confirm: false,
            purge: false,
            draft: false,
            dry_run: false,
        };
        let page = delete_or_discard(ConfluenceContentType::Page, "12345", options)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            page,
            "confluence_delete deletes a page \u{2014} pass `confirm: true` to proceed. The pages \
             and folders under it are not deleted, but move up: `dry_run: true` says where."
        );
        let post = delete_or_discard(ConfluenceContentType::BlogPost, "777", options)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            post,
            "confluence_blog_delete deletes a blog post \u{2014} pass `confirm: true` to proceed."
        );
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_destructive_handlers_without_confirm_send_nothing() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());

        for purge in [None, Some(false), Some(true)] {
            let error = make_server()
                .confluence_attachment_delete(Parameters(ConfluenceAttachmentDeleteParams {
                    dry_run: false,
                    attachment_id: "att1".to_string(),
                    confirm: false,
                    purge,
                }))
                .await
                .unwrap_err();
            assert!(error.message.contains("confirm: true"), "{}", error.message);
        }
        let error = make_server()
            .confluence_watcher_remove(Parameters(ConfluenceWatcherRemoveParams {
                dry_run: false,
                watch: ConfluenceWatchParams {
                    content_id: Some("12345".to_string()),
                    ..ConfluenceWatchParams::default()
                },
                confirm: false,
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("confirm: true"), "{}", error.message);
        let error = make_server()
            .confluence_restriction_revoke(Parameters(ConfluenceRestrictionRevokeParams {
                dry_run: false,
                content_id: "12345".to_string(),
                operation: "read".to_string(),
                account_id: None,
                group: Some("devs".to_string()),
                confirm: false,
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("confirm: true"), "{}", error.message);

        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    /// rust-works/jiraiya#494: a confirmed delete of a trashed attachment is
    /// refused with nothing sent, and `purge: true` still purges it.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_delete_refuses_a_trashed_attachment_without_purge() {
        use wiremock::matchers::{method, path, query_param};
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/attachments/att1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att1", "title": "a.png", "status": "trashed", "pageId": "12345"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/attachments/att1"))
            .and(query_param("purge", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let params = |purge| {
            Parameters(ConfluenceAttachmentDeleteParams {
                dry_run: false,
                attachment_id: "att1".to_string(),
                confirm: true,
                purge,
            })
        };

        for purge in [None, Some(false)] {
            let error = make_server()
                .confluence_attachment_delete(params(purge))
                .await
                .unwrap_err();
            assert!(
                error.message.contains(
                    "Attachment att1 is already in the trash; pass --purge (MCP: `purge`)"
                ),
                "{}",
                error.message
            );
        }
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());

        let purged = make_server()
            .confluence_attachment_delete(params(Some(true)))
            .await
            .unwrap();
        assert!(format!("{purged:?}").contains("Deleted attachment att1 (purged)."));
    }

    // ── confluence_set_owner (rust-works/jiraiya#764) ──

    const OWNER: &str = "0123456789abcdef01234567";
    const NEW_OWNER: &str = "123456:00000000-0000-0000-0000-000000000000";

    /// A server whose published page 12345 is owned by [`OWNER`], and whose
    /// updates leave it owned by [`NEW_OWNER`].
    async fn owned_page() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                    "version": {"number": 3}, "ownerId": OWNER,
                    "body": {"atlas_doc_format":
                        {"value": crate::test_support::paragraph_body("kept").to_string()}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"ownerId": NEW_OWNER, "version": {"number": 4}}),
                ),
            )
            .mount(&server)
            .await;
        server
    }

    fn set_owner_params(account_id: &str) -> ConfluenceSetOwnerParams {
        ConfluenceSetOwnerParams {
            id: "12345".to_string(),
            account_id: account_id.to_string(),
            allow_unchanged: false,
            overwrite_editor_draft: false,
            confirm: true,
            dry_run: false,
        }
    }

    #[tokio::test]
    async fn set_owner_needs_confirmation() {
        let mut params = set_owner_params(NEW_OWNER);
        params.confirm = false;
        let error = run_confluence_set_owner(&params)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("pass `confirm: true`"), "{error}");
    }

    #[tokio::test]
    async fn set_owner_text_previews_changes_or_leaves_the_page() {
        let server = owned_page().await;
        let api = phase2d_mock_api(&server);
        let mut params = set_owner_params(NEW_OWNER);
        params.dry_run = true;
        let yaml = set_owner_text(&api, &params).await.unwrap();
        assert!(
            yaml.contains(&format!(
                "outcome: Would change the owner of page 12345 (Plan) from {OWNER} to {NEW_OWNER}."
            )),
            "{yaml}"
        );
        assert!(yaml.contains("method: PUT"), "{yaml}");
        assert!(yaml.contains("path: /wiki/api/v2/pages/12345"), "{yaml}");
        assert!(yaml.contains("ownerId:"), "{yaml}");
        assert!(yaml.contains("text: kept"), "{yaml}");

        let unchanged = set_owner_text(&api, &set_owner_params(OWNER))
            .await
            .unwrap();
        assert!(
            unchanged.contains("set `allow_unchanged: true`"),
            "{unchanged}"
        );
        assert!(received_with(&server, "PUT").await.is_empty());

        let done = set_owner_text(&api, &set_owner_params(NEW_OWNER))
            .await
            .unwrap();
        assert_eq!(
            done,
            format!("Changed the owner of page 12345 (Plan) from {OWNER} to {NEW_OWNER}.")
        );
        assert_eq!(received_with(&server, "PUT").await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_set_owner_handler_calls_the_api() {
        let _lock = env_lock();
        let server = owned_page().await;
        let _env = EnvGuard::set(&server.uri());
        let result = make_server()
            .confluence_set_owner(Parameters(set_owner_params(NEW_OWNER)))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
        assert_eq!(received_with(&server, "PUT").await.len(), 1);
    }

    // ── confluence_publish, confluence_restore, draft discard (issue rust-works/jiraiya#91) ──

    /// A server whose page 12345 is `status` (at version 1 as a draft, and
    /// version 3 otherwise), with a body that says `pending`.
    async fn lifecycle_server(status: &str) -> wiremock::MockServer {
        lifecycle_server_with(status, serde_json::json!([])).await
    }

    /// [`lifecycle_server`], with the pages of space ENG (ID 1) that hold the
    /// title `holders`.
    async fn lifecycle_server_with(
        status: &str,
        holders: serde_json::Value,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let body = serde_json::json!({
            "version": 1, "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "pending"}]}]
        })
        .to_string();
        let version = if status == "draft" { 1 } else { 3 };
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_space_title_holders(&server, "1", holders).await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": status, "spaceId": "1",
                    "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": body}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/version"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"number": 4})),
            )
            .mount(&server)
            .await;
        server
    }

    /// The requests `server` received with `verb`.
    async fn received_with(server: &wiremock::MockServer, verb: &str) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == verb)
            .collect()
    }

    fn restore_params(version: Option<u32>, dry_run: bool) -> ConfluenceRestoreParams {
        ConfluenceRestoreParams {
            id: "12345".to_string(),
            version,
            message: None,
            restore_title: false,
            detach_comments: false,
            overwrite_editor_draft: false,
            dry_run,
        }
    }

    #[tokio::test]
    async fn publish_text_publishes_the_draft() {
        let server = lifecycle_server("draft").await;
        let text = publish_text(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            false,
        )
        .await
        .unwrap();
        assert_eq!(text, "Published page 12345 (Plan) as version 1.");
        let puts = received_with(&server, "PUT").await;
        let body: serde_json::Value = puts[0].body_json().unwrap();
        assert_eq!(body["status"], "current");
        assert_eq!(body["version"]["number"], 1);
        assert!(body["body"]["value"].as_str().unwrap().contains("pending"));
    }

    #[tokio::test]
    async fn publish_text_dry_run_returns_the_request() {
        let server = lifecycle_server("draft").await;
        let yaml = publish_text(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            true,
        )
        .await
        .unwrap();
        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("method: PUT"), "{yaml}");
        assert!(yaml.contains("path: /wiki/api/v2/pages/12345"), "{yaml}");
        assert!(yaml.contains("status: current"), "{yaml}");
        assert!(yaml.contains("text: pending"), "{yaml}");
        assert!(received_with(&server, "PUT").await.is_empty());
    }

    #[tokio::test]
    async fn publish_and_restore_text_refuse_a_title_another_page_holds() {
        let holders = serde_json::json!([{"id": "555", "title": "plan", "status": "current"}]);
        let drafts = lifecycle_server_with("draft", holders.clone()).await;
        let trashed = lifecycle_server_with("trashed", holders).await;
        for dry_run in [true, false] {
            let error = publish_text(
                &phase2d_mock_api(&drafts),
                ConfluenceContentType::Page,
                "12345",
                dry_run,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.starts_with("Page 12345 was not published: its title \"Plan\" is taken"),
                "{error}"
            );
            let error = restore_text(
                &phase2d_mock_api(&trashed),
                ConfluenceContentType::Page,
                &restore_params(None, dry_run),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.starts_with(
                    "Page 12345 was not restored from the trash: its title \"Plan\" is taken"
                ),
                "{error}"
            );
        }
        assert!(received_with(&drafts, "PUT").await.is_empty());
        assert!(received_with(&trashed, "PUT").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_publish_and_restore_handlers_refuse_a_taken_title_in_a_dry_run() {
        let _lock = env_lock();
        let holders = serde_json::json!([{"id": "555", "title": "Plan", "status": "archived"}]);
        let drafts = lifecycle_server_with("draft", holders.clone()).await;
        let trashed = lifecycle_server_with("trashed", holders).await;
        let tools = make_server();

        let env = EnvGuard::set(&drafts.uri());
        let error = tools
            .confluence_publish(Parameters(ConfluencePublishParams {
                id: "12345".to_string(),
                dry_run: true,
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("archived page 555"), "{error:?}");
        drop(env);

        let _env = EnvGuard::set(&trashed.uri());
        let error = tools
            .confluence_restore(Parameters(restore_params(None, true)))
            .await
            .unwrap_err();
        assert!(error.message.contains("archived page 555"), "{error:?}");
        assert!(received_with(&drafts, "PUT").await.is_empty());
        assert!(received_with(&trashed, "PUT").await.is_empty());
    }

    #[tokio::test]
    async fn publish_text_refuses_a_published_page() {
        let server = lifecycle_server("current").await;
        let error = publish_text(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("already published"), "{error}");
        assert!(received_with(&server, "PUT").await.is_empty());
    }

    /// [`lifecycle_server`] with a trashed page that, read again without its
    /// body after the restore, is answered with `read_back`.
    async fn restore_server(read_back: wiremock::ResponseTemplate) -> wiremock::MockServer {
        let server = lifecycle_server("trashed").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param_is_missing("body-format"))
            .respond_with(read_back)
            .with_priority(1)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn restore_text_restores_a_trashed_page() {
        let server = restore_server(wiremock::ResponseTemplate::new(200).set_body_json(
            serde_json::json!({
                "id": "12345", "status": "current", "parentId": "100", "parentType": "page"
            }),
        ))
        .await;
        let api = phase2d_mock_api(&server);
        let preview = restore_text(
            &api,
            ConfluenceContentType::Page,
            &restore_params(None, true),
        )
        .await
        .unwrap();
        assert!(preview.contains("method: PUT"), "{preview}");
        let preview: serde_json::Value = serde_norway::from_str(&preview).unwrap();
        assert_eq!(
            preview["outcome"],
            "Page 12345 (Plan) would be restored from the trash. Confluence puts it under \
             the space's home page, wherever it was before."
        );
        assert!(received_with(&server, "PUT").await.is_empty());
        // A dry run reads the page once.
        assert_eq!(page_reads(&server).await, 1);

        let text = restore_text(
            &api,
            ConfluenceContentType::Page,
            &restore_params(None, false),
        )
        .await
        .unwrap();
        assert_eq!(
            text,
            "Restored page 12345 (Plan) from the trash. It is now under page 100. Confluence \
             puts it under the space's home page, wherever it was before. To move it, call \
             `confluence_move` with `page_id: \"12345\"` and, as `target_id`, the ID of the \
             page or folder to put it under."
        );
        assert_eq!(page_reads(&server).await, 3);
        let body: serde_json::Value = received_with(&server, "PUT").await[0].body_json().unwrap();
        assert_eq!(body["status"], "current");
        assert_eq!(body["version"]["number"], 4);
    }

    /// How many times `server` was asked for page 12345.
    async fn page_reads(server: &wiremock::MockServer) -> usize {
        received_with(server, "GET")
            .await
            .iter()
            .filter(|r| r.url.path() == "/wiki/api/v2/pages/12345")
            .count()
    }

    #[tokio::test]
    async fn a_restore_dry_run_is_yaml_whatever_the_title_holds() {
        // Characters a YAML parser does not accept unescaped.
        let title = "Plan \"A\"\u{7f}\u{96}\u{2028}\u{ffff}";
        let server = lifecycle_server("trashed").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": title, "status": "trashed", "spaceId": "1",
                    "version": {"number": 3}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let preview = restore_text(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            &restore_params(None, true),
        )
        .await
        .unwrap();
        let preview: serde_json::Value = serde_norway::from_str(&preview).unwrap();
        let outcome = preview["outcome"].as_str().unwrap();
        assert!(outcome.contains(title), "{outcome:?}");
    }

    #[tokio::test]
    async fn restore_text_warns_when_the_restored_page_cannot_be_read_back() {
        let server = restore_server(wiremock::ResponseTemplate::new(500)).await;
        let text = restore_text(
            &phase2d_mock_api(&server),
            ConfluenceContentType::Page,
            &restore_params(None, false),
        )
        .await
        .unwrap();
        assert!(
            text.starts_with(
                "warning: Page 12345 was restored from the trash, but where it is now could \
                 not be read: "
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\nRestored page 12345 (Plan) from the trash. Confluence puts it under the \
                 space's home page, wherever it was before. To move it, "
            ),
            "{text}"
        );
        assert!(!text.contains("It is now"), "{text}");
        assert_eq!(received_with(&server, "PUT").await.len(), 1);
    }

    #[tokio::test]
    async fn restore_text_restores_a_version() {
        let server = lifecycle_server("current").await;
        let api = phase2d_mock_api(&server);
        let mut params = restore_params(Some(2), true);
        params.message = Some("Back".to_string());
        params.restore_title = true;
        let preview = restore_text(&api, ConfluenceContentType::Page, &params)
            .await
            .unwrap();
        assert!(preview.contains("method: POST"), "{preview}");
        assert!(
            preview.contains("path: /wiki/rest/api/content/12345/version"),
            "{preview}"
        );
        assert!(preview.contains("versionNumber: 2"), "{preview}");
        assert!(preview.ends_with("\nrestored_title: Plan\n"), "{preview}");
        let parsed: serde_json::Value = serde_norway::from_str(&preview).unwrap();
        assert_eq!(parsed["restored_title"], "Plan");
        assert!(received_with(&server, "POST").await.is_empty());

        params.dry_run = false;
        let text = restore_text(&api, ConfluenceContentType::Page, &params)
            .await
            .unwrap();
        assert_eq!(
            text,
            "Restored version 2 and its title \"Plan\" of page 12345 as version 4."
        );
        let body: serde_json::Value = received_with(&server, "POST").await[0].body_json().unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "operationKey": "restore",
                "params": {"versionNumber": 2, "message": "Back", "restoreTitle": true}
            })
        );
    }

    #[tokio::test]
    async fn a_version_restore_dry_run_is_yaml_whatever_the_title_holds() {
        // Characters a YAML parser rejects or reads back as another character
        // when JSON-quoted: U+007F, U+0085, U+0096 and U+FFFF.
        let odd = "Plan \"A\": \u{7f}\u{85}\u{96}\u{2028}\u{feff}\u{ffff}\u{1}\n# b";
        // A title long enough for the emitter to fold.
        let long = "word ".repeat(80);
        for title in [odd, long.as_str()] {
            let server = lifecycle_server("current").await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param("version", "2"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12345", "title": title, "status": "current", "spaceId": "1",
                        "version": {"number": 2}
                    }),
                ))
                .with_priority(1)
                .mount(&server)
                .await;
            let mut params = restore_params(Some(2), true);
            params.restore_title = true;
            let preview = restore_text(
                &phase2d_mock_api(&server),
                ConfluenceContentType::Page,
                &params,
            )
            .await
            .unwrap();
            let (parsed, _) = parse_with_warnings(&preview);
            assert_eq!(parsed["restored_title"].as_str(), Some(title), "{preview}");
            assert_eq!(parsed["method"].as_str(), Some("POST"), "{preview}");
            assert!(received_with(&server, "POST").await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_version_restore_of_a_live_doc_warns_of_typing() {
        // Issue rust-works/jiraiya#680: whether it is one comes from the plan's
        // read of the page.
        for (live, dry_run) in [(true, true), (true, false), (false, true), (false, false)] {
            let server = lifecycle_server("current").await;
            let answer = crate::test_support::content_answer(
                "12345",
                "1",
                ("current", 4),
                "Plan",
                &crate::test_support::paragraph_body("Text."),
            );
            let answer = if live {
                crate::test_support::as_live_doc(answer)
            } else {
                answer
            };
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param_is_missing("get-draft"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(answer))
                .with_priority(2)
                .mount(&server)
                .await;
            crate::test_support::mount_editor_draft(
                &server,
                "pages",
                "12345",
                "Plan",
                &crate::test_support::paragraph_body("Text."),
            )
            .await;
            let result = restore_text(
                &phase2d_mock_api(&server),
                ConfluenceContentType::Page,
                &restore_params(Some(2), dry_run),
            )
            .await
            .unwrap();
            assert_eq!(
                result.contains("page 12345 is a live doc, and a restore replaces its body"),
                live,
                "{result}"
            );
            assert_eq!(
                received_with(&server, "POST").await.len(),
                usize::from(!dry_run)
            );
        }
    }

    #[tokio::test]
    async fn restore_text_refuses_a_version_whose_title_was_taken() {
        for dry_run in [true, false] {
            let server = lifecycle_server_with(
                "current",
                serde_json::json!([{"id": "555", "title": "OLD", "status": "archived"}]),
            )
            .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param("version", "2"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "12345", "title": "Old", "status": "historical", "spaceId": "1",
                        "version": {"number": 2}
                    }),
                ))
                .with_priority(1)
                .mount(&server)
                .await;
            let api = phase2d_mock_api(&server);
            let mut params = restore_params(Some(2), dry_run);
            params.restore_title = true;
            let error = restore_text(&api, ConfluenceContentType::Page, &params)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with(
                    "Version 2 of page 12345 was not restored: its title \"Old\" is taken in \
                     space ENG: archived page 555"
                ),
                "{error}"
            );
            assert!(received_with(&server, "POST").await.is_empty());
        }
    }

    #[test]
    fn version_options_need_a_version() {
        let mut params = restore_params(None, false);
        params.restore_title = true;
        assert!(check_restore_params(ConfluenceContentType::Page, &params).is_err());
        params.restore_title = false;
        params.message = Some("m".to_string());
        assert!(check_restore_params(ConfluenceContentType::Page, &params).is_err());
        params.message = None;
        params.detach_comments = true;
        assert!(check_restore_params(ConfluenceContentType::Page, &params)
            .unwrap_err()
            .to_string()
            .contains("`detach_comments`"));
        params.version = Some(1);
        check_restore_params(ConfluenceContentType::Page, &params).unwrap();
    }

    /// [`lifecycle_server`] for a current page whose body has open inline
    /// comment 101 on "pending", and whose version 2 has the text without the
    /// highlight.
    async fn commented_lifecycle_server() -> wiremock::MockServer {
        use wiremock::matchers::{method, path, query_param};
        let body = |marked: bool| {
            let mut text = serde_json::json!({"type": "text", "text": "pending"});
            if marked {
                text["marks"] = serde_json::json!([{
                    "type": "annotation",
                    "attrs": {"id": "m", "annotationType": "inlineComment"}
                }]);
            }
            serde_json::json!({
                "version": 1, "type": "doc",
                "content": [{"type": "paragraph", "content": [text]}]
            })
            .to_string()
        };
        let page = |version: u32, marked: bool| {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                "version": {"number": version},
                "body": {"atlas_doc_format": {"value": body(marked)}}
            }))
        };
        let server = lifecycle_server("current").await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("version", "2"))
            .respond_with(page(2, false))
            .with_priority(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "atlas_doc_format"))
            .respond_with(page(3, true))
            .with_priority(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "101",
                        "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                        "properties": {
                            "inlineMarkerRef": "m", "inlineOriginalSelection": "pending"
                        }
                    }]
                })),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn restore_text_refuses_a_version_that_detaches_an_open_comment() {
        // Issue #329: restoring the version detached the comment silently.
        for dry_run in [true, false] {
            let server = commented_lifecycle_server().await;
            let api = phase2d_mock_api(&server);
            let error = restore_text(
                &api,
                ConfluenceContentType::Page,
                &restore_params(Some(2), dry_run),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.starts_with(
                    "Refusing to restore version 2 of page 12345: its body lacks the highlight \
                     of 1 open inline comment (comment 101 on \"pending\")"
                ),
                "{error}"
            );
            assert!(
                error.ends_with("To detach it anyway, set `detach_comments: true`"),
                "{error}"
            );
            assert!(received_with(&server, "POST").await.is_empty());
        }
    }

    #[tokio::test]
    async fn restore_text_detaches_comments_when_asked_and_says_so() {
        let server = commented_lifecycle_server().await;
        let api = phase2d_mock_api(&server);
        let mut params = restore_params(Some(2), true);
        params.detach_comments = true;
        let warning = "detaching 1 open inline comment from the text of page 12345 \
                       (comment 101 on \"pending\"); `comment reanchor` (MCP: \
                       `confluence_comment_reanchor`) attaches one to text again";
        params.restore_title = true;
        let preview = restore_text(&api, ConfluenceContentType::Page, &params)
            .await
            .unwrap();
        // Issue #340: the warning joins the preview's YAML document, beside
        // the title the restore brings back.
        let (parsed, warnings) = parse_with_warnings(&preview);
        assert_eq!(warnings, [warning], "{preview}");
        assert_eq!(parsed["method"].as_str(), Some("POST"), "{preview}");
        assert_eq!(
            parsed["body"]["params"]["versionNumber"].as_u64(),
            Some(2),
            "{preview}"
        );
        assert_eq!(parsed["restored_title"].as_str(), Some("Plan"), "{preview}");
        assert!(received_with(&server, "POST").await.is_empty());

        params.restore_title = false;
        params.dry_run = false;
        let text = restore_text(&api, ConfluenceContentType::Page, &params)
            .await
            .unwrap();
        assert_eq!(
            text,
            format!("warning: {warning}\nRestored version 2 of page 12345 as version 4.")
        );
        let posts = received_with(&server, "POST").await;
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].body_json::<serde_json::Value>().unwrap(),
            serde_json::json!({
                "operationKey": "restore",
                "params": {"versionNumber": 2, "restoreTitle": false}
            })
        );
        let gets: Vec<String> = received_with(&server, "GET")
            .await
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(
            gets.contains(&"/wiki/api/v2/pages/12345/inline-comments".to_string()),
            "{gets:?}"
        );
    }

    #[tokio::test]
    async fn restore_text_refuses_a_version_over_unpublished_editor_changes() {
        // Issue #485.
        let server = lifecycle_server("current").await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Plan",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let api = phase2d_mock_api(&server);
        for dry_run in [true, false] {
            let error = restore_text(
                &api,
                ConfluenceContentType::Page,
                &restore_params(Some(2), dry_run),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.starts_with("Refusing to restore version 2 of page 12345: its draft"),
                "{error}"
            );
            assert!(
                error.ends_with("To restore it anyway, set `overwrite_editor_draft: true`"),
                "{error}"
            );

            let mut params = restore_params(Some(2), dry_run);
            params.overwrite_editor_draft = true;
            let text = restore_text(&api, ConfluenceContentType::Page, &params)
                .await
                .unwrap();
            assert!(
                text.contains("the restore can discard unpublished changes"),
                "dry run {dry_run}: {text}"
            );
        }
        // Only the forced restore that was not a dry run was sent.
        assert_eq!(received_with(&server, "POST").await.len(), 1);
    }

    #[test]
    fn overwrite_editor_draft_applies_only_to_restoring_a_version() {
        let mut params = restore_params(None, true);
        params.overwrite_editor_draft = true;
        let error = check_restore_params(ConfluenceContentType::Page, &params)
            .unwrap_err()
            .to_string();
        assert!(error.contains("`overwrite_editor_draft` apply"), "{error}");
        params.version = Some(2);
        check_restore_params(ConfluenceContentType::Page, &params).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_restore_handler_reports_a_detaching_version_as_a_tool_error() {
        let _lock = env_lock();
        let server = commented_lifecycle_server().await;
        let _env = EnvGuard::set(&server.uri());
        let error = make_server()
            .confluence_restore(Parameters(restore_params(Some(2), true)))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("Refusing to restore version 2"),
            "{error:?}"
        );
        assert!(received_with(&server, "POST").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_delete_names_the_parent_the_page_was_under() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "status": "current", "parentId": "456", "parentType": "folder"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        let params = |purge| ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: true,
            purge,
            draft: None,
            dry_run: false,
            ..Default::default()
        };

        let text = run_confluence_delete(&params(None)).await.unwrap();
        assert_eq!(
            text,
            "Moved page 12345 to the trash. It was under folder 456; a restore from the trash \
             puts it under the space's home page."
        );
        // Purged, it cannot be restored.
        let text = run_confluence_delete(&params(Some(true))).await.unwrap();
        assert_eq!(
            text,
            "Moved page 12345 to the trash, then purged it (deleted permanently)"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_confluence_delete_discards_a_draft() {
        let _lock = env_lock();
        let server = lifecycle_server("draft").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("draft", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let text = run_confluence_delete(&ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: true,
            purge: None,
            draft: Some(true),
            dry_run: false,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(text, "Discarded draft 12345");
    }

    #[tokio::test]
    async fn run_confluence_delete_refuses_draft_with_purge() {
        let error = run_confluence_delete(&ConfluenceDeleteParams {
            id: "12345".to_string(),
            confirm: true,
            purge: Some(true),
            draft: Some(true),
            dry_run: false,
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cannot be combined"), "{error}");
    }

    // ── rust-works/jiraiya#196: a delete's dry run says what it does ──

    /// A server holding page 12345 and blog post 777 in `status`; any
    /// `DELETE` it receives would succeed.
    async fn delete_dry_run_site(status: &str) -> wiremock::MockServer {
        use wiremock::matchers::{method, path_regex};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path_regex(r"^/wiki/api/v2/(pages/12345|blogposts/777)$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"status": status, "parentId": "456", "parentType": "folder"}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    async fn sent_deletes(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .count()
    }

    fn delete_options(purge: bool, draft: bool) -> DeleteOptions {
        DeleteOptions {
            confirm: false,
            purge,
            draft,
            dry_run: true,
        }
    }

    #[tokio::test]
    async fn a_delete_dry_run_under_a_pat_names_the_v1_requests() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/content/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "type": "blogpost", "status": "current"}),
            ))
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let yaml = delete_or_discard_with(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            true,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Blog post 777 would be moved to the trash, then purged \
             (deleted permanently).\nrequests:\n\
             - method: DELETE\n  path: /rest/api/content/777\n\
             - method: DELETE\n  path: /rest/api/content/777?status=trashed\n"
        );
        let error =
            delete_or_discard_with(&api, ConfluenceContentType::Page, "777", false, true, true)
                .await
                .unwrap_err()
                .to_string();
        assert!(
            error.starts_with("Discarding a Confluence draft"),
            "{error}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delete_dry_run_reports_the_outcome_and_requests_for_each_status() {
        let _lock = env_lock();
        for (content_type, id) in [
            (ConfluenceContentType::Page, "12345"),
            (ConfluenceContentType::BlogPost, "777"),
        ] {
            let what = content_type.capitalized();
            let path = format!("/wiki/api/v2/{}/{id}", content_type.collection());
            // What a page's children do, which a blog post has none of.
            let kids = |note: &str| {
                if content_type.is_page() {
                    format!(" Any pages and folders under it would move up to folder 456{note}")
                } else {
                    String::new()
                }
            };
            let restore = kids(", not be deleted, and a restore would not move them back.");
            let purged = kids(", not be deleted.");
            for (status, purge, draft, outcome, queries) in [
                (
                    "current",
                    false,
                    false,
                    format!("moved to the trash.{restore}"),
                    vec![""],
                ),
                (
                    "archived",
                    false,
                    false,
                    format!("moved to the trash.{restore}"),
                    vec![""],
                ),
                (
                    "current",
                    true,
                    false,
                    format!("moved to the trash, then purged (deleted permanently).{purged}"),
                    vec!["", "?purge=true"],
                ),
                (
                    "trashed",
                    true,
                    false,
                    "purged from the trash (deleted permanently).".to_string(),
                    vec!["?purge=true"],
                ),
                (
                    "draft",
                    false,
                    true,
                    "discarded (deleted permanently, not moved to the trash).".to_string(),
                    vec!["?draft=true"],
                ),
            ] {
                let server = delete_dry_run_site(status).await;
                let _env = EnvGuard::set(&server.uri());
                let yaml = delete_or_discard(content_type, id, delete_options(purge, draft))
                    .await
                    .unwrap();
                let requests = queries
                    .iter()
                    .map(|query| format!("- method: DELETE\n  path: {path}{query}\n"))
                    .collect::<Vec<_>>()
                    .concat();
                assert_eq!(
                    yaml,
                    format!(
                        "dry_run: true\noutcome: {what} {id} would be {outcome}\n\
                         requests:\n{requests}"
                    )
                );
                assert_eq!(sent_deletes(&server).await, 0, "{status}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delete_dry_run_fails_where_the_delete_would_be_refused() {
        let _lock = env_lock();
        for (content_type, id) in [
            (ConfluenceContentType::Page, "12345"),
            (ConfluenceContentType::BlogPost, "777"),
        ] {
            let what = content_type.to_string();
            for (status, purge, draft, verb, reason) in [
                (
                    "trashed",
                    false,
                    false,
                    "Deleting",
                    "is already in the trash",
                ),
                (
                    "draft",
                    false,
                    false,
                    "Deleting",
                    "discard it with `--draft`",
                ),
                (
                    "draft",
                    true,
                    false,
                    "Deleting",
                    "discard it with `--draft`",
                ),
                ("current", false, true, "Discarding", "is published"),
                (
                    "archived",
                    false,
                    true,
                    "Discarding",
                    "is archived, not a draft",
                ),
                (
                    "trashed",
                    false,
                    true,
                    "Discarding",
                    "is trashed, not a draft",
                ),
            ] {
                let server = delete_dry_run_site(status).await;
                let _env = EnvGuard::set(&server.uri());
                let err = delete_or_discard(content_type, id, delete_options(purge, draft))
                    .await
                    .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("{verb} {what} {id} would be refused")
                );
                assert!(format!("{err:#}").contains(reason), "{err:#}");
                assert_eq!(sent_deletes(&server).await, 0, "{status}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delete_dry_run_of_a_missing_page_reports_the_read_error() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let err = delete_or_discard(
            ConfluenceContentType::Page,
            "12345",
            delete_options(false, false),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("Page 12345 not found"), "{err}");
        // The 404 is kept beneath it: no blog post has the ID either, and
        // the lookup of what it is gets no answer here.
        assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
        let requests: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            requests,
            [
                "/wiki/api/v2/pages/12345",
                "/wiki/api/v2/blogposts/12345",
                "/wiki/api/v2/folders/12345",
                "/wiki/rest/api/content/12345"
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_delete_handlers_take_dry_run_without_confirm() {
        let _lock = env_lock();
        let server = delete_dry_run_site("trashed").await;
        let _env = EnvGuard::set(&server.uri());
        let tools = make_server();

        let page = tools
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "12345".to_string(),
                confirm: false,
                purge: Some(true),
                draft: None,
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(
            result_text(&page).contains("path: /wiki/api/v2/pages/12345?purge=true"),
            "{}",
            result_text(&page)
        );

        let blog_post = tools
            .confluence_blog_delete(Parameters(
                crate::mcp::confluence_blog_tools::ConfluenceBlogDeleteParams {
                    id: "777".to_string(),
                    confirm: false,
                    purge: None,
                    draft: None,
                    dry_run: true,
                },
            ))
            .await
            .unwrap_err();
        assert!(
            blog_post
                .message
                .starts_with("Deleting blog post 777 would be refused"),
            "{blog_post:?}"
        );
        assert_eq!(sent_deletes(&server).await, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_publish_and_restore_handlers_call_the_api() {
        let _lock = env_lock();
        let drafts = lifecycle_server("draft").await;
        let server = lifecycle_server("current").await;
        let tools = make_server();

        let env = EnvGuard::set(&drafts.uri());
        let published = tools
            .confluence_publish(Parameters(ConfluencePublishParams {
                id: "12345".to_string(),
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(!published.is_error.unwrap_or(false));
        drop(env);

        let _env = EnvGuard::set(&server.uri());
        let restored = tools
            .confluence_restore(Parameters(restore_params(Some(1), false)))
            .await
            .unwrap();
        assert!(!restored.is_error.unwrap_or(false));
        assert_eq!(received_with(&drafts, "PUT").await.len(), 1);
        assert_eq!(received_with(&server, "POST").await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_publish_refuses_a_draft_with_media_confluence_cannot_find() {
        use wiremock::matchers::{method, path};
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"id": "UNKNOWN_MEDIA_ID", "collection": "",
                    "__fileName": "notes.txt"}}]}]});
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());
        for dry_run in [false, true] {
            let err = make_server()
                .confluence_publish(Parameters(ConfluencePublishParams {
                    id: "12345".to_string(),
                    dry_run,
                }))
                .await
                .unwrap_err();
            assert!(
                err.message.starts_with(
                    "Refusing to publish page 12345: its body holds an inline file named \
                     \"notes.txt\""
                ),
                "{}",
                err.message
            );
            assert!(
                err.message
                    .ends_with("Restore the attachment first, or remove it from the draft"),
                "{}",
                err.message
            );
        }
        assert!(received_with(&server, "PUT").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_publish_and_restore_handlers_report_errors() {
        let _lock = env_lock();
        clear_env();
        let tools = make_server();
        assert!(tools
            .confluence_publish(Parameters(ConfluencePublishParams {
                id: "12345".to_string(),
                dry_run: false,
            }))
            .await
            .is_err());
        assert!(tools
            .confluence_restore(Parameters(restore_params(None, false)))
            .await
            .is_err());
    }

    // ── confluence_task_* handlers ──────────────────────────────────

    fn mcp_task_json(id: &str, status: &str) -> serde_json::Value {
        let body = serde_json::json!({
            "type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Ship it"}]}]
        })
        .to_string();
        serde_json::json!({
            "id": id,
            "status": status,
            "spaceId": "100",
            "pageId": "200",
            "body": {"atlas_doc_format": {"value": body}}
        })
    }

    fn result_text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_list_handler_translates_filters() {
        use wiremock::matchers::{method, path, query_param};
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/rest/api/user/current"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"accountId": "acc-me", "displayName": "Me"})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "100", "key": "ENG"}]})),
            )
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .and(query_param("status", "complete"))
            .and(query_param("completed-by", "acc-me"))
            .and(query_param("space-id", "100"))
            .and(query_param("blogpost-id", "300"))
            .and(query_param("completed-at-from", "1798675200000"))
            .and(query_param("limit", "25"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [mcp_task_json("301", "complete")],
                    "_links": {"next": "/wiki/api/v2/tasks?cursor=c2"}
                })),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());

        let result = make_server()
            .confluence_task_list(Parameters(ConfluenceTaskListParams {
                status: Some("Complete".to_string()),
                completed_by: Some("me".to_string()),
                space: Some("ENG".to_string()),
                blog_post_id: Some("300".to_string()),
                completed_from: Some("2026-12-31".to_string()),
                ..ConfluenceTaskListParams::default()
            }))
            .await
            .unwrap();
        let yaml = result_text(&result);
        assert!(yaml.contains("id: \"301\""), "{yaml}");
        assert!(yaml.contains("text: Ship it"), "{yaml}");
        assert!(yaml.contains("next_cursor: c2"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_list_handler_rejects_a_bad_status_without_a_request() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let err = make_server()
            .confluence_task_list(Parameters(ConfluenceTaskListParams {
                status: Some("done".to_string()),
                ..ConfluenceTaskListParams::default()
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid task status"), "{err}");
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_get_handler_returns_the_task() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(mcp_task_json("301", "incomplete")),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_task_get(Parameters(ConfluenceTaskGetParams {
                task_id: "301".to_string(),
            }))
            .await
            .unwrap();
        let yaml = result_text(&result);
        assert!(yaml.contains("status: incomplete"), "{yaml}");
        assert!(yaml.contains("pageId: \"200\""), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_update_handler_puts_the_status() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(mcp_task_json("301", "complete")),
            )
            .expect(1)
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/tasks/301"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"status": "incomplete"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(mcp_task_json("301", "incomplete")),
            )
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let result = make_server()
            .confluence_task_update(Parameters(ConfluenceTaskUpdateParams {
                task_id: "301".to_string(),
                status: "incomplete".to_string(),
            }))
            .await
            .unwrap();
        let yaml = result_text(&result);
        assert!(yaml.contains("changed: true"), "{yaml}");
        assert!(yaml.contains("status: incomplete"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_update_handler_rejects_a_bad_status_without_a_request() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let err = make_server()
            .confluence_task_update(Parameters(ConfluenceTaskUpdateParams {
                task_id: "301".to_string(),
                status: "closed".to_string(),
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid task status"), "{err}");
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_task_handlers_fail_without_credentials() {
        let _lock = env_lock();
        clear_env();
        let server = make_server();
        assert!(server
            .confluence_task_list(Parameters(ConfluenceTaskListParams::default()))
            .await
            .is_err());
        assert!(server
            .confluence_task_get(Parameters(ConfluenceTaskGetParams {
                task_id: "1".to_string(),
            }))
            .await
            .is_err());
        assert!(server
            .confluence_task_update(Parameters(ConfluenceTaskUpdateParams {
                task_id: "1".to_string(),
                status: "complete".to_string(),
            }))
            .await
            .is_err());
    }

    // ── Blog post comments and labels (#128) ───────────────────────

    #[tokio::test]
    async fn comment_and_label_helpers_address_a_blog_post() {
        let server = wiremock::MockServer::start().await;
        let get = |path: &str, body: serde_json::Value| {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path.to_string()))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
        };
        get(
            "/wiki/api/v2/blogposts/777",
            serde_json::json!({
                "id": "777", "title": "Release notes", "status": "current",
                "spaceId": "98", "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"the anchor\"}]}]}"}}
            }),
        )
        .mount(&server)
        .await;
        get("/wiki/api/v2/spaces/98", serde_json::json!({"key": "ENG"}))
            .mount(&server)
            .await;
        get(
            "/wiki/api/v2/blogposts/777/footer-comments",
            serde_json::json!({"results": [{"id": "f1", "version": {"number": 1}}]}),
        )
        .expect(1)
        .mount(&server)
        .await;
        get(
            "/wiki/api/v2/blogposts/777/labels",
            serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
        )
        // Listed, then read to say what the ID is before an add and a removal.
        .expect(3)
        .mount(&server)
        .await;
        for kind in ["footer-comments", "inline-comments"] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(format!("/wiki/api/v2/{kind}")))
                .and(wiremock::matchers::body_partial_json(
                    serde_json::json!({"blogPostId": "777"}),
                ))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "c1"})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = phase2d_mock_api(&server);
        let blog = ConfluenceContentType::BlogPost;
        let yaml = list_comments_yaml(
            &api,
            blog,
            "777",
            CommentKindSelector::Footer,
            0,
            ContentFormat::Jfm,
        )
        .await
        .unwrap();
        assert!(yaml.contains("f1"), "{yaml}");
        let yaml = add_comment_result(&api, blog, "777", "Hello", false)
            .await
            .unwrap();
        assert!(yaml.contains("to blog post 777"), "{yaml}");
        let yaml = add_inline_comment_result(&api, blog, "777", "Note", "the anchor", None, false)
            .await
            .unwrap();
        assert!(yaml.contains("to blog post 777"), "{yaml}");
        let yaml = list_labels_yaml(&api, blog, "777", 0).await.unwrap();
        assert!(yaml.contains("news"), "{yaml}");
        let yaml = add_labels_result(&api, blog, "777", &["news".to_string()])
            .await
            .unwrap();
        assert!(yaml.contains("to blog post 777"), "{yaml}");
        let labels = ["news".to_string()];
        let err = remove_labels_result(&api, blog, "777", &labels, false, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Refusing to remove labels from blog post 777"),
            "{err}"
        );
        let yaml = remove_labels_result(&api, blog, "777", &labels, true, false)
            .await
            .unwrap();
        assert!(yaml.contains("from blog post 777"), "{yaml}");
        let requests = server.received_requests().await.unwrap();
        assert!(
            !requests.iter().any(|r| r.url.path().contains("/pages/")),
            "{requests:?}"
        );
    }

    // ── rust-works/jiraiya#166: folders ────────────────────────────────

    fn folder_create_params(
        parent_id: Option<&str>,
        dry_run: bool,
    ) -> ConfluenceFolderCreateParams {
        ConfluenceFolderCreateParams {
            space_key: "ENG".to_string(),
            title: "Plans".to_string(),
            parent_id: parent_id.map(String::from),
            dry_run,
        }
    }

    fn folder_delete_params(confirm: bool, dry_run: bool) -> ConfluenceFolderDeleteParams {
        ConfluenceFolderDeleteParams {
            id: "555".to_string(),
            confirm,
            dry_run,
        }
    }

    /// The requests of `method` the server received.
    async fn requests_of(server: &wiremock::MockServer, method: &str) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == method)
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_create_posts_the_folder_and_returns_it() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder_space(&server).await;
        crate::test_support::mount_parent(&server, "100", "current", 98765, "ENG").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/folders"))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"spaceId": "98765", "title": "Plans", "parentId": "100"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(crate::test_support::folder_json("555", "current")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_folder_create(Parameters(folder_create_params(Some("100"), false)))
            .await
            .unwrap();

        let yaml = result_text(&result);
        assert!(yaml.contains("id: \"555\""), "{yaml}");
        assert!(yaml.contains("space_key: ENG"), "{yaml}");
        assert!(yaml.contains("parent_type: page"), "{yaml}");
        assert!(!yaml.contains("ancestors"), "{yaml}");
    }

    #[tokio::test]
    async fn confluence_folder_create_dry_run_returns_the_request_and_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder_space(&server).await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let yaml = folder_create_text(&api, &folder_create_params(None, true))
            .await
            .unwrap();

        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("method: POST"), "{yaml}");
        assert!(yaml.contains("path: /wiki/api/v2/folders"), "{yaml}");
        assert!(yaml.contains("spaceId: '98765'"), "{yaml}");
        assert!(!yaml.contains("parentId"), "{yaml}");
        assert!(requests_of(&server, "POST").await.is_empty());
    }

    #[tokio::test]
    async fn confluence_folder_create_refuses_a_blank_title_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let params = ConfluenceFolderCreateParams {
            title: " ".to_string(),
            ..folder_create_params(None, true)
        };

        let err = folder_create_text(&api, &params).await.unwrap_err();

        assert!(err.to_string().contains("must not be blank"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_get_returns_the_folder_with_its_ancestors() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "current").await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_folder_get(Parameters(ConfluenceFolderGetParams {
                id: "555".to_string(),
            }))
            .await
            .unwrap();

        let yaml = result_text(&result);
        assert!(yaml.contains("title: Plans"), "{yaml}");
        assert!(yaml.contains("status: current"), "{yaml}");
        assert!(
            yaml.contains("ancestors:\n  - id: \"100\"\n    type: page"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn confluence_folder_delete_refuses_without_confirm_before_any_request() {
        let err = run_confluence_folder_delete(&folder_delete_params(false, false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("pass `confirm: true`"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_delete_trashes_the_folder_and_says_where_its_children_went() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "current").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/folders/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_folder_delete(Parameters(folder_delete_params(true, false)))
            .await
            .unwrap();

        assert_eq!(
            result_text(&result),
            "Moved folder 555 (Plans) to the trash. Its pages and folders moved up to page 100."
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_delete_dry_run_needs_no_confirm_and_deletes_nothing() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "current").await;
        let _env = EnvGuard::set(&server.uri());

        let text = run_confluence_folder_delete(&folder_delete_params(false, true))
            .await
            .unwrap();

        assert!(text.contains("dry_run: true"), "{text}");
        assert!(
            text.contains(
                "Folder 555 (Plans) would be moved to the trash. Its pages and folders would \
                 move up to page 100, not be deleted."
            ),
            "{text}"
        );
        assert!(text.contains("method: DELETE"), "{text}");
        assert!(text.contains("path: /wiki/api/v2/folders/555"), "{text}");
        assert!(requests_of(&server, "DELETE").await.is_empty());
    }

    #[tokio::test]
    async fn confluence_folder_delete_dry_run_of_a_trashed_folder_says_it_would_be_refused() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "trashed").await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let err = folder_delete_text(&api, &folder_delete_params(false, true))
            .await
            .unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("Deleting folder 555 would be refused"),
            "{message}"
        );
        assert!(message.contains("already in the trash"), "{message}");
        assert!(requests_of(&server, "DELETE").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_tools_report_a_failure_as_a_tool_error() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let tools = make_server();

        // Nothing is mounted, so every request gets a 404.
        let get = tools
            .confluence_folder_get(Parameters(ConfluenceFolderGetParams {
                id: "555".to_string(),
            }))
            .await;
        let create = tools
            .confluence_folder_create(Parameters(folder_create_params(None, false)))
            .await;
        let delete = tools
            .confluence_folder_delete(Parameters(folder_delete_params(true, false)))
            .await;
        let restore = tools
            .confluence_folder_restore(Parameters(folder_restore_params(false)))
            .await;

        for result in [get, create, delete, restore] {
            assert!(result.is_err());
        }
    }

    // ── rust-works/jiraiya#342: folder restore and duplicate titles ─────

    fn folder_restore_params(dry_run: bool) -> ConfluenceFolderRestoreParams {
        ConfluenceFolderRestoreParams {
            id: "555".to_string(),
            dry_run,
        }
    }

    #[tokio::test]
    async fn confluence_folder_create_dry_run_refuses_a_title_another_folder_holds() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder_space(&server).await;
        crate::test_support::mount_folder_titles(
            &server,
            serde_json::json!([{"id": "777", "type": "folder", "title": "plans", "status": "current"}]),
        )
        .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let err = folder_create_text(&api, &folder_create_params(None, true))
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("is taken in space ENG: folder 777 is titled \"plans\""),
            "{err}"
        );
        assert!(requests_of(&server, "POST").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_folder_restore_restores_the_folder_and_returns_it() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder_restore(&server, "555", 1).await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_folder_restore(Parameters(folder_restore_params(false)))
            .await
            .unwrap();

        let yaml = result_text(&result);
        assert!(yaml.contains("status: current"), "{yaml}");
        assert!(yaml.contains("parent_id: \"200\""), "{yaml}");
        let puts = requests_of(&server, "PUT").await;
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].url.path(), "/wiki/rest/api/content/555");
        assert_eq!(
            puts[0].body_json::<serde_json::Value>().unwrap(),
            serde_json::json!({
                "id": "555", "type": "folder", "status": "current", "title": "Plans",
                "version": {"number": 4},
            })
        );
    }

    #[tokio::test]
    async fn confluence_folder_restore_dry_run_returns_the_request_and_restores_nothing() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder_restore(&server, "555", 1).await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let yaml = folder_restore_text(&api, &folder_restore_params(true))
            .await
            .unwrap();

        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("method: PUT"), "{yaml}");
        assert!(yaml.contains("path: /wiki/rest/api/content/555"), "{yaml}");
        assert!(yaml.contains("status: current"), "{yaml}");
        assert!(yaml.contains("type: folder"), "{yaml}");
        assert!(requests_of(&server, "PUT").await.is_empty());
    }

    #[tokio::test]
    async fn confluence_folder_restore_dry_run_of_a_current_folder_says_it_would_be_refused() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "current").await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let err = folder_restore_text(&api, &folder_restore_params(true))
            .await
            .unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("Restoring folder 555 would be refused"),
            "{message}"
        );
        assert!(message.contains("not in the trash"), "{message}");
        assert!(requests_of(&server, "PUT").await.is_empty());
    }

    // ── rust-works/jiraiya#510: attachment restore ────────────────────

    fn attachment_restore_params(dry_run: bool) -> ConfluenceAttachmentRestoreParams {
        ConfluenceAttachmentRestoreParams {
            attachment_id: "att-1".to_string(),
            dry_run,
        }
    }

    async fn mount_trashed_attachment_restore(server: &wiremock::MockServer, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/attachments/{id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "diagram.png",
                    "status": "trashed",
                    "mediaType": "image/png",
                    "fileSize": 12,
                    "version": {"number": 2},
                    "pageId": "12345"
                })),
            )
            .up_to_n_times(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/attachments/{id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "diagram.png",
                    "status": "current",
                    "mediaType": "image/png",
                    "fileSize": 12,
                    "version": {"number": 3},
                    "pageId": "12345"
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/{id}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(server)
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_restore_restores_the_attachment_and_returns_it() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment_restore(&server, "att-1").await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_attachment_restore(Parameters(attachment_restore_params(false)))
            .await
            .unwrap();

        let yaml = result_text(&result);
        assert!(yaml.contains("id: att-1"), "{yaml}");
        assert!(yaml.contains("title: diagram.png"), "{yaml}");
        assert!(yaml.contains("version: 3"), "{yaml}");
        let puts = requests_of(&server, "PUT").await;
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].url.path(), "/wiki/rest/api/content/att-1");
        assert_eq!(
            puts[0].body_json::<serde_json::Value>().unwrap(),
            serde_json::json!({
                "id": "att-1",
                "type": "attachment",
                "status": "current",
                "title": "diagram.png",
                "version": {"number": 3},
            })
        );
    }

    #[tokio::test]
    async fn confluence_attachment_restore_dry_run_returns_the_request_and_restores_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment_restore(&server, "att-1").await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let yaml = attachment_restore_text(&api, &attachment_restore_params(true))
            .await
            .unwrap();

        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("method: PUT"), "{yaml}");
        assert!(
            yaml.contains("path: /wiki/rest/api/content/att-1"),
            "{yaml}"
        );
        assert!(yaml.contains("status: current"), "{yaml}");
        assert!(yaml.contains("type: attachment"), "{yaml}");
        assert!(requests_of(&server, "PUT").await.is_empty());
    }

    #[tokio::test]
    async fn confluence_attachment_restore_dry_run_of_a_current_attachment_says_it_would_be_refused(
    ) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "diagram.png",
                    "status": "current",
                    "pageId": "12345"
                })),
            )
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());

        let err = attachment_restore_text(&api, &attachment_restore_params(true))
            .await
            .unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("Restoring attachment att-1 would be refused"),
            "{message}"
        );
        assert!(message.contains("not in the trash"), "{message}");
        assert!(requests_of(&server, "PUT").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_attachment_restore_reports_a_failure_as_a_tool_error() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());

        let result = make_server()
            .confluence_attachment_restore(Parameters(attachment_restore_params(false)))
            .await;
        assert!(result.is_err());
    }

    // ── The other content type's ID ─────────────────────────────────

    #[tokio::test]
    async fn tools_given_the_other_content_types_id_say_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let hint = other_type_hint("777", asked, BLOG_FLAG_MCP);
            for tool in [
                "history",
                "comment_list_all",
                "comment_list_footer",
                "comment_list_inline",
                "comment_add",
                "comment_add_inline",
            ] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = phase2d_mock_api(&server);
                let result = match tool {
                    "history" => fetch_history_yaml(&api, asked, "777", None, 20).await,
                    "comment_list_all" => {
                        list_comments_yaml(
                            &api,
                            asked,
                            "777",
                            CommentKindSelector::All,
                            25,
                            ContentFormat::Jfm,
                        )
                        .await
                    }
                    "comment_list_footer" => {
                        list_comments_yaml(
                            &api,
                            asked,
                            "777",
                            CommentKindSelector::Footer,
                            25,
                            ContentFormat::Jfm,
                        )
                        .await
                    }
                    "comment_list_inline" => {
                        list_comments_yaml(
                            &api,
                            asked,
                            "777",
                            CommentKindSelector::Inline,
                            25,
                            ContentFormat::Jfm,
                        )
                        .await
                    }
                    "comment_add" => {
                        add_comment_result(&api, asked, "777", "A comment", false).await
                    }
                    "comment_add_inline" => {
                        add_inline_comment_result(
                            &api,
                            asked,
                            "777",
                            "A comment",
                            "text",
                            None,
                            false,
                        )
                        .await
                    }
                    _ => unreachable!("{tool}"),
                };
                assert_eq!(result.unwrap_err().to_string(), hint, "{tool}");
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    /// A page's ID given with `blog: true` is refused by every label tool,
    /// saying to drop it, and a blog post's ID given without it is read as a
    /// blog post's and named so.
    #[tokio::test]
    async fn the_label_tools_tell_a_pages_id_from_a_blog_posts() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let blog = ConfluenceContentType::BlogPost;
        let hint = other_type_hint("777", blog, LABELS_MCP);
        let labels = ["news".to_string()];
        for tool in ["list", "add", "remove"] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", blog).await;
            let api = phase2d_mock_api(&server);
            let result = match tool {
                "list" => list_labels_yaml(&api, blog, "777", 0).await,
                "add" => add_labels_result(&api, blog, "777", &labels).await,
                _ => remove_labels_result(&api, blog, "777", &labels, true, false).await,
            };
            assert_eq!(result.unwrap_err().to_string(), hint, "{tool}");
            assert_other_type_probed(&server, "777", blog).await;
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/labels",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let api = phase2d_mock_api(&server);
        let page = ConfluenceContentType::Page;
        let yaml = list_labels_yaml(&api, page, "777", 0).await.unwrap();
        assert!(yaml.contains("news"), "{yaml}");
        let yaml = add_labels_result(&api, page, "777", &labels).await.unwrap();
        assert!(
            yaml.contains("Added no labels to blog post 777. Already on it: news."),
            "{yaml}"
        );
        // `labels` is there when nothing was added.
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["labels"].as_sequence().map(Vec::len), Some(0));
        assert_eq!(parsed["already_present"][0].as_str(), Some("news"));
        let yaml = remove_labels_result(&api, page, "777", &labels, true, false)
            .await
            .unwrap();
        assert!(
            yaml.contains("Removed 1 label(s) from blog post 777."),
            "{yaml}"
        );
    }

    /// A folder or other content is refused by every label tool, naming it,
    /// with nothing changed.
    #[tokio::test]
    async fn the_label_tools_refuse_a_folder() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_read_as_folder(&server, "777").await;
        let api = phase2d_mock_api(&server);
        let labels = ["news".to_string()];
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            let expected = format!(
                "777 is a folder, not a {}: jiraiya labels only pages and blog posts \
                 (`confluence_folder_get` shows a folder)",
                if blog {
                    "blog post"
                } else {
                    "page or blog post"
                }
            );
            for (tool, result) in [
                ("list", list_labels_yaml(&api, asked, "777", 0).await),
                ("add", add_labels_result(&api, asked, "777", &labels).await),
                (
                    "remove",
                    remove_labels_result(&api, asked, "777", &labels, true, false).await,
                ),
            ] {
                assert_eq!(result.unwrap_err().to_string(), expected, "{tool} {blog}");
            }
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn compare_audit_and_reanchor_of_the_other_content_types_id_say_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            let hint = other_type_hint("777", asked, BLOG_FLAG_MCP);
            for tool in ["compare", "audit", "reanchor_dry_run", "reanchor"] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = phase2d_mock_api(&server);
                let result = match tool {
                    "compare" => {
                        let params = ConfluenceCompareParams {
                            id: "777".to_string(),
                            blog,
                            from: None,
                            to: None,
                            detail: None,
                            include: None,
                            ignore_whitespace: None,
                            min_change_chars: None,
                            filter_sections: None,
                            budget: None,
                        };
                        fetch_compare_yaml(&api, &server.uri(), &params).await
                    }
                    "audit" => audit_comments_yaml(&api, asked, "777").await,
                    _ => {
                        let dry_run = tool == "reanchor_dry_run";
                        reanchor_comment_result(
                            &api, asked, "777", "ic1", "text", None, false, dry_run,
                        )
                        .await
                    }
                };
                assert_eq!(result.unwrap_err().to_string(), hint, "{tool}");
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    #[tokio::test]
    async fn tools_given_a_folders_id_name_the_tools_for_it() {
        use crate::test_support::{assert_looked_up_as_folder, mount_read_as_folder};
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("hello.txt");
        std::fs::write(&file, "hi").unwrap();
        let file = file.to_str().unwrap();
        let page = ConfluenceContentType::Page;
        let read = "777 is a folder, not a page: use `confluence_folder_get` for a folder, or \
                    `confluence_children` to list what it holds";
        let delete = "777 is a folder, not a page: use `confluence_folder_delete` for a folder, \
                      which only moves it to the trash";
        let either = "777 is a folder, not a page: use `confluence_folder_get` or \
                      `confluence_children` for a folder";
        let attachments = "777 is a folder, not a page or blog post: a folder holds no \
                           attachments (`confluence_folder_get` shows it)";
        for (tool, expected) in [
            ("read", read),
            ("delete_dry_run", delete),
            ("delete", delete),
            ("history", either),
            ("attachment_list", attachments),
            ("attachment_upload", attachments),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_folder(&server, "777").await;
            let _env = EnvGuard::set(&server.uri());
            let api = phase2d_mock_api(&server);
            let result = match tool {
                "read" => read_content(page, "777", ContentFormat::Jfm, None, None).await,
                "delete_dry_run" => {
                    delete_or_discard_with(&api, page, "777", false, false, true).await
                }
                "delete" => delete_or_discard_with(&api, page, "777", false, false, false).await,
                "history" => fetch_history_yaml(&api, page, "777", None, 20).await,
                "attachment_list" => list_attachments_yaml(&api, "777", None, 25).await,
                _ => upload_attachment_result(&api, "777", file, None, None, false).await,
            };
            assert_eq!(result.unwrap_err().to_string(), expected, "{tool}");
            assert_looked_up_as_folder(&server, "777", 1).await;
        }
    }

    #[tokio::test]
    async fn read_and_write_of_the_other_content_types_id_name_the_tool_for_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for tool in [
                "read",
                "read_version",
                "read_to_file",
                "write",
                "write_dry_run",
            ] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let _env = EnvGuard::set(&server.uri());
                let out_path = tmp.path().join(format!("{asked:?}-{tool}.md"));
                let output = OutputFile::prepare(out_path.to_str().unwrap(), false).unwrap();
                let (result, hint) = match tool {
                    "read" => (
                        read_content(asked, "777", ContentFormat::Jfm, None, None).await,
                        READ_MCP,
                    ),
                    "read_version" => (
                        read_content(asked, "777", ContentFormat::Jfm, None, Some(2)).await,
                        READ_MCP,
                    ),
                    "read_to_file" => (
                        read_content(asked, "777", ContentFormat::Jfm, Some(&output), None).await,
                        READ_TO_FILE_MCP,
                    ),
                    _ => (
                        write_content(
                            asked,
                            "777",
                            "A body",
                            ContentFormat::Jfm,
                            WriteOptions {
                                version_message: None,
                                allow_mismatch: false,
                                ignore_version: false,
                                detach_comments: false,
                                unlink_media: false,
                                allow_unchanged: false,
                                overwrite_editor_draft: false,
                                dry_run: tool == "write_dry_run",
                            },
                        )
                        .await,
                        WRITE_MCP,
                    ),
                };
                assert_eq!(
                    result.unwrap_err().to_string(),
                    other_type_hint("777", asked, hint),
                    "{tool}"
                );
                assert_other_type_probed(&server, "777", asked).await;
                assert!(!out_path.exists(), "{tool}");
            }
        }
    }

    #[tokio::test]
    async fn delete_publish_and_restore_of_the_other_content_types_id_name_the_tool_for_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let _lock = env_lock();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for tool in [
                "delete",
                "delete_dry_run",
                "discard",
                "publish",
                "publish_dry_run",
                "restore",
                "restore_dry_run",
                "restore_version",
                "restore_version_dry_run",
            ] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let _env = EnvGuard::set(&server.uri());
                let api = ConfluenceApi::new(
                    crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "t")
                        .unwrap(),
                );
                let dry_run = tool.ends_with("_dry_run");
                let restore = |version| ConfluenceRestoreParams {
                    id: "777".to_string(),
                    ..restore_params(version, dry_run)
                };
                let (result, hint) = match tool.trim_end_matches("_dry_run") {
                    "delete" | "discard" => (
                        delete_or_discard(
                            asked,
                            "777",
                            DeleteOptions {
                                confirm: !dry_run,
                                purge: false,
                                draft: tool == "discard",
                                dry_run,
                            },
                        )
                        .await,
                        DELETE_MCP,
                    ),
                    "publish" => (publish_text(&api, asked, "777", dry_run).await, PUBLISH_MCP),
                    "restore" => (restore_text(&api, asked, &restore(None)).await, RESTORE_MCP),
                    _ => (
                        restore_text(&api, asked, &restore(Some(1))).await,
                        RESTORE_MCP,
                    ),
                };
                assert_eq!(
                    result.unwrap_err().to_string(),
                    other_type_hint("777", asked, hint),
                    "{tool}"
                );
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    // ── rendered reads (issue #448) ─────────────────────────────────

    #[test]
    fn rendered_and_format_exclude_each_other() {
        assert!(matches!(
            parse_read_as(None, Some(true), true).unwrap(),
            ReadAs::Rendered { jira: true }
        ));
        for rendered in [None, Some(false)] {
            assert!(matches!(
                parse_read_as(Some("adf"), rendered, true).unwrap(),
                ReadAs::Source(ContentFormat::Adf)
            ));
        }
        assert!(parse_read_as(Some("xml"), None, true).is_err());
        for format in ["jfm", "adf", "storage"] {
            let error = parse_read_as(Some(format), Some(true), true).unwrap_err();
            assert!(error.to_string().contains("cannot be combined"), "{error}");
        }
        for raw in ["storage", "STORAGE"] {
            assert!(matches!(
                parse_read_as(Some(raw), None, true).unwrap(),
                ReadAs::Storage
            ));
        }
        let section = SectionReadParams {
            section: Some("Intro".to_string()),
            level: None,
            occurrence: None,
        };
        let error =
            read_as_of(Some("storage"), None, &section, &ToolAccess::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot be combined with `format: \"storage\"`"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_storage_returns_raw_xhtml_and_is_capped() {
        use crate::test_support::HomeGuard;
        let home = HomeGuard::new();
        let storage_xml = format!("<p>{}</p>", "x".repeat(200));
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .and(wiremock::matchers::query_param("version", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Storage Page",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 2},
                    "body": {"storage": {"representation": "storage", "value": storage_xml}}
                })),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let params = || -> ConfluenceReadParams {
            serde_json::from_value(
                serde_json::json!({"id": "12345", "format": "storage", "version": 2}),
            )
            .unwrap()
        };
        let out_path = home.path().join("page.xml");

        let inline = make_server()
            .confluence_read(Parameters(params()))
            .await
            .unwrap();
        let summary = make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: params(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();

        assert_eq!(inline.content.len(), 1);
        let text = &inline.content[0].as_text().unwrap().text;
        assert_eq!(text, &storage_xml);
        let summary = &summary.content[0].as_text().unwrap().text;
        assert!(summary.contains("format: storage"), "{summary}");
        assert_eq!(&std::fs::read_to_string(&out_path).unwrap(), text);

        // Under a cap, inline storage output is truncated; file output is whole.
        std::fs::create_dir_all(home.path().join(".jiraiya")).unwrap();
        std::fs::write(
            home.path().join(".jiraiya/settings.json"),
            r#"{"mcp": {"max_response_bytes": 100}}"#,
        )
        .unwrap();
        let capped = make_server()
            .confluence_read(Parameters(params()))
            .await
            .unwrap();
        make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: params(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: Some(true),
            }))
            .await
            .unwrap();

        assert_eq!(capped.content.len(), 2);
        let body = &capped.content[0].as_text().unwrap().text;
        assert!(body.ends_with("[output truncated]"), "{body}");
        assert!(capped.content[1]
            .as_text()
            .unwrap()
            .text
            .contains(r#""truncated":true"#));
        assert_eq!(&std::fs::read_to_string(&out_path).unwrap(), &storage_xml);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_storage_read_names_the_other_types_tool() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let _lock = env_lock();
        let dir = tempfile::tempdir().unwrap();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for to_file in [false, true] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let _env = EnvGuard::set(&server.uri());
                let output =
                    OutputFile::prepare(dir.path().join("out.xml").to_str().unwrap(), false)
                        .unwrap();

                let error = read_content(
                    asked,
                    "777",
                    ReadAs::Storage,
                    to_file.then_some(&output),
                    None,
                )
                .await
                .unwrap_err();

                let hint = if to_file { READ_TO_FILE_MCP } else { READ_MCP };
                assert_eq!(error.to_string(), other_type_hint("777", asked, hint));
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    /// A rendered read answers inline, up to the response cap, and
    /// `confluence_read_to_file` writes all of it.
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_read_rendered_returns_the_macro_output_and_is_capped() {
        use crate::test_support::{
            assert_rendered_macros, mount_rendered, HomeGuard, RENDERED_MACRO_HTML,
        };
        // Holds the environment lock, as `env_lock` does.
        let home = HomeGuard::new();
        let srv = wiremock::MockServer::start().await;
        mount_rendered(
            &srv,
            ConfluenceContentType::Page,
            Some(2),
            RENDERED_MACRO_HTML,
        )
        .await;
        let _env = EnvGuard::set(&srv.uri());
        let params = || -> ConfluenceReadParams {
            serde_json::from_value(
                serde_json::json!({"id": "12345", "rendered": true, "version": 2}),
            )
            .unwrap()
        };
        let out_path = home.path().join("rendered.md");

        let inline = make_server()
            .confluence_read(Parameters(params()))
            .await
            .unwrap();
        let summary = make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: params(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();

        assert_eq!(inline.content.len(), 1);
        let text = &inline.content[0].as_text().unwrap().text;
        assert_rendered_macros(text);
        let summary = &summary.content[0].as_text().unwrap().text;
        assert!(summary.contains("format: rendered"), "{summary}");
        assert_eq!(&std::fs::read_to_string(&out_path).unwrap(), text);

        // Under a cap, the inline answer is cut and says so; the file is whole.
        std::fs::create_dir_all(home.path().join(".jiraiya")).unwrap();
        std::fs::write(
            home.path().join(".jiraiya/settings.json"),
            r#"{"mcp": {"max_response_bytes": 100}}"#,
        )
        .unwrap();
        let capped = make_server()
            .confluence_read(Parameters(params()))
            .await
            .unwrap();
        make_server()
            .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                read: params(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: Some(true),
            }))
            .await
            .unwrap();

        assert_eq!(capped.content.len(), 2);
        let body = &capped.content[0].as_text().unwrap().text;
        assert!(body.ends_with("[output truncated]"), "{body}");
        assert!(
            body.starts_with("---\ntype: confluence-rendered\n"),
            "{body}"
        );
        assert!(capped.content[1]
            .as_text()
            .unwrap()
            .text
            .contains(r#""truncated":true"#));
        assert_eq!(&std::fs::read_to_string(&out_path).unwrap(), text);
    }

    /// A rendered read fills in what Confluence leaves to the browser (issue
    /// rust-works/jiraiya#569), for a page and a blog post alike.
    #[tokio::test(flavor = "current_thread")]
    async fn a_rendered_read_fills_in_jira_issues_and_page_trees() {
        let _lock = env_lock();
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let srv = wiremock::MockServer::start().await;
            crate::test_support::mount_browser_macros(&srv, content_type).await;
            let _env = EnvGuard::set(&srv.uri());
            let text = read_content(
                content_type,
                "12345",
                ReadAs::Rendered { jira: true },
                None,
                None,
            )
            .await
            .unwrap();
            crate::test_support::assert_filled_macros(&text);
        }
    }

    /// A server whose tool selection hides `jira_read` reads no issue for a
    /// rendered read, whichever tool makes it (issue rust-works/jiraiya#569).
    #[tokio::test(flavor = "current_thread")]
    async fn a_rendered_read_reads_jira_only_where_jira_read_is_exposed() {
        use crate::mcp::toolsets::ToolSelection;

        let home = tempfile::tempdir().unwrap();
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            crate::test_support::mount_browser_macros(&srv, content_type).await;
        }
        let _env = EnvGuard::set(&srv.uri());
        let toolsets = |names: &[&str]| Some(names.iter().map(ToString::to_string).collect());
        for (selection, reads) in [
            (ToolSelection::default(), true),
            (
                ToolSelection {
                    read_only: true,
                    ..ToolSelection::default()
                },
                // It keeps `jira_read`.
                true,
            ),
            (
                ToolSelection {
                    disabled_tools: vec!["jira_read".to_string()],
                    ..ToolSelection::default()
                },
                false,
            ),
            (
                ToolSelection {
                    toolsets: toolsets(&["confluence"]),
                    ..ToolSelection::default()
                },
                false,
            ),
        ] {
            let server = JiraiyaServer::with_tool_selection(&selection).unwrap();
            let asked_before = bulk_reads(&srv).await;
            let params = || serde_json::json!({"id": "12345", "rendered": true});
            let mut answers = Vec::new();
            let inline = server
                .confluence_read(Parameters(serde_json::from_value(params()).unwrap()))
                .await
                .unwrap();
            answers.push(inline.content[0].as_text().unwrap().text.clone());
            let blog = server
                .confluence_blog_read(Parameters(serde_json::from_value(params()).unwrap()))
                .await
                .unwrap();
            answers.push(blog.content[0].as_text().unwrap().text.clone());
            for (at, blog) in [false, true].into_iter().enumerate() {
                let out = home.path().join(format!("{at}.md"));
                let mut to_file = params();
                to_file["output_file"] = serde_json::json!(out.to_str().unwrap());
                to_file["overwrite"] = serde_json::json!(true);
                if blog {
                    server
                        .confluence_blog_read_to_file(Parameters(
                            serde_json::from_value(to_file).unwrap(),
                        ))
                        .await
                        .unwrap();
                } else {
                    server
                        .confluence_read_to_file(Parameters(
                            serde_json::from_value(to_file).unwrap(),
                        ))
                        .await
                        .unwrap();
                }
                answers.push(std::fs::read_to_string(&out).unwrap());
            }
            for answer in &answers {
                if reads {
                    crate::test_support::assert_filled_macros(answer);
                } else {
                    assert!(
                        answer.contains("this server does not expose jira_read"),
                        "{answer}"
                    );
                    assert!(!answer.contains("Fix the login"), "{answer}");
                    // The page tree is Confluence's, and still listed.
                    assert!(answer.contains("- [Child]("), "{answer}");
                }
            }
            let asked = bulk_reads(&srv).await - asked_before;
            assert_eq!(
                asked,
                if reads { answers.len() } else { 0 },
                "{selection:?}"
            );
        }
    }

    /// How many bulk issue reads `server` has received.
    async fn bulk_reads(server: &wiremock::MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/rest/api/3/issue/bulkfetch")
            .count()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_rendered_read_refuses_a_format_and_names_the_other_types_tool() {
        let _lock = env_lock();
        for tool_params in [
            serde_json::json!({"id": "12345", "rendered": true, "format": "jfm"}),
            serde_json::json!({"id": "12345", "format": "xml"}),
        ] {
            let params: ConfluenceReadParams = serde_json::from_value(tool_params.clone()).unwrap();
            let inline = make_server().confluence_read(Parameters(params)).await;
            assert!(inline.is_err(), "{tool_params}");
            let to_file = make_server()
                .confluence_read_to_file(Parameters(ConfluenceReadToFileParams {
                    read: serde_json::from_value(tool_params.clone()).unwrap(),
                    output_file: "/nonexistent_zxq/never.md".to_string(),
                    overwrite: None,
                }))
                .await;
            assert!(
                !to_file.unwrap_err().message.contains("nonexistent_zxq"),
                "{tool_params}"
            );
        }

        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let dir = tempfile::tempdir().unwrap();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for to_file in [false, true] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let _env = EnvGuard::set(&server.uri());
                let output =
                    OutputFile::prepare(dir.path().join("out.md").to_str().unwrap(), false)
                        .unwrap();

                let error = read_content(
                    asked,
                    "777",
                    ReadAs::Rendered { jira: true },
                    to_file.then_some(&output),
                    None,
                )
                .await
                .unwrap_err();

                let hint = if to_file { READ_TO_FILE_MCP } else { READ_MCP };
                assert_eq!(error.to_string(), other_type_hint("777", asked, hint));
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    /// Every tool that takes a body refuses a rendered read of one, whole or
    /// without its frontmatter, before sending anything.
    #[tokio::test(flavor = "current_thread")]
    async fn no_confluence_tool_writes_a_rendered_read() {
        use crate::atlassian::confluence_rendered::RenderedContent;
        use crate::mcp::patch_tools::ConfluencePatchParams;

        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());
        let document = RenderedContent {
            content_type: ConfluenceContentType::Page,
            id: "12345".to_string(),
            title: "Title".to_string(),
            space_key: "SPACE".to_string(),
            status: "current".to_string(),
            version: Some(1),
            parent_id: None,
            html: "<p>Included text</p>".to_string(),
        }
        .to_document(&srv.uri())
        .unwrap();
        let body = document.split_once("\n---\n").unwrap().1.to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rendered.md");
        std::fs::write(&path, &document).unwrap();
        let server = make_server();

        fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Parameters<T> {
            Parameters(serde_json::from_value(value).unwrap())
        }
        #[track_caller]
        fn refused(result: Result<CallToolResult, McpError>) {
            let error = result.unwrap_err();
            assert!(
                error.message.contains("rendered, read-only view"),
                "{}",
                error.message
            );
        }
        use serde_json::json;

        for text in [&document, &body] {
            for dry_run in [false, true] {
                refused(
                    server
                        .confluence_write(params(
                            json!({"id": "12345", "content": text, "dry_run": dry_run}),
                        ))
                        .await,
                );
                refused(
                    server
                        .confluence_create(params(json!({
                            "space_key": "SPACE", "title": "New", "content": text,
                            "dry_run": dry_run
                        })))
                        .await,
                );
                refused(
                    server
                        .confluence_create(params(json!({"document": text, "dry_run": dry_run})))
                        .await,
                );
            }
            refused(
                server
                    .confluence_write(params(
                        json!({"id": "12345", "content": text, "format": "adf"}),
                    ))
                    .await,
            );
            refused(
                server
                    .confluence_comment_add(params(json!({"id": "12345", "content": text})))
                    .await,
            );
            refused(
                server
                    .confluence_patch(params::<ConfluencePatchParams>(json!({
                        "id": "12345", "section": "Included", "content": text
                    })))
                    .await,
            );
        }
        refused(
            server
                .confluence_write(params(
                    json!({"id": "12345", "content_path": path.to_str().unwrap()}),
                ))
                .await,
        );

        let sent = srv.received_requests().await.unwrap();
        assert!(sent.is_empty(), "{sent:?}");
    }

    // ── media Confluence cannot find (rust-works/jiraiya#580) ──────

    /// A comment body holding an inline file and an image whose attachments
    /// are in the trash.
    const UNKNOWN_MEDIA_COMMENT: &str =
        "See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} here.\n\n\
         ![](){type=file id=UNKNOWN_MEDIA_ID collection=}\n";

    /// A tool call's result and the warnings it reported.
    type CommentCall = (Result<CallToolResult, McpError>, Vec<String>);

    /// Calls each tool that sends a comment body, in the order add, add
    /// inline, reply and edit, with [`UNKNOWN_MEDIA_COMMENT`] and the
    /// parameters of `unlink`.
    async fn call_comment_body_tools(unlink: serde_json::Value) -> [CommentCall; 4] {
        fn params<T: serde::de::DeserializeOwned>(
            mut value: serde_json::Value,
            unlink: &serde_json::Value,
        ) -> Parameters<T> {
            value["content"] = UNKNOWN_MEDIA_COMMENT.into();
            let object = value.as_object_mut().unwrap();
            object.extend(unlink.as_object().unwrap().clone());
            Parameters(serde_json::from_value(value).unwrap())
        }
        use crate::atlassian::warnings::collect;
        use serde_json::json;

        let server = make_server();
        [
            collect(server.confluence_comment_add(params(json!({"id": "12345"}), &unlink))).await,
            collect(server.confluence_comment_add_inline(params(
                json!({"id": "12345", "anchor_text": "the anchor"}),
                &unlink,
            )))
            .await,
            collect(server.confluence_comment_reply(params(
                json!({"comment_id": "555", "kind": "footer"}),
                &unlink,
            )))
            .await,
            collect(server.confluence_comment_edit(params(
                json!({"comment_id": "555", "kind": "footer"}),
                &unlink,
            )))
            .await,
        ]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn comment_tools_refuse_media_confluence_cannot_find_before_any_request() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&srv.uri());

        for unlink in [
            serde_json::json!({}),
            serde_json::json!({"unlink_media": false}),
        ] {
            let starts = [
                "Refusing to comment on page 12345: the comment's body holds 2 media",
                "Refusing to comment on page 12345: the comment's body holds 2 media",
                "Refusing to reply to footer comment 555: the reply's body holds 2 media",
                "Refusing to edit footer comment 555: the new body holds 2 media",
            ];
            for ((result, _), start) in call_comment_body_tools(unlink)
                .await
                .into_iter()
                .zip(starts)
            {
                let error = result.unwrap_err().message;
                assert!(error.contains(start), "{error}");
                assert!(
                    error.ends_with("To unlink them anyway, set `unlink_media: true`"),
                    "{error}"
                );
            }
        }
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn comment_tools_with_unlink_media_send_the_comment_with_a_warning() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mock_page_with_anchor(&srv, "12345", "the anchor").await;
        comment_get_mock("footer-comments").mount(&srv).await;
        for (verb, endpoint) in [
            ("POST", "/wiki/api/v2/footer-comments"),
            ("POST", "/wiki/api/v2/inline-comments"),
            ("PUT", "/wiki/api/v2/footer-comments/555"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method(verb))
                .and(wiremock::matchers::path(endpoint))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "c9"})),
                )
                .mount(&srv)
                .await;
        }
        let _env = EnvGuard::set(&srv.uri());

        let calls = call_comment_body_tools(serde_json::json!({"unlink_media": true})).await;
        for (result, warnings) in calls {
            result.unwrap();
            // The body's inline file is also moved (issue #724).
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings[0].contains("will not stay"), "{warnings:?}");
            assert!(warnings[1].contains("`UNKNOWN_ATTACHMENT`"), "{warnings:?}");
        }
        let sent: Vec<(String, String)> = srv
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                let adf = body["body"]["value"].as_str().unwrap().to_string();
                (format!("{} {}", r.method, r.url.path()), adf)
            })
            .collect();
        let requests: Vec<&str> = sent.iter().map(|(request, _)| request.as_str()).collect();
        assert_eq!(
            requests,
            [
                "POST /wiki/api/v2/footer-comments",
                "POST /wiki/api/v2/inline-comments",
                "POST /wiki/api/v2/footer-comments",
                "PUT /wiki/api/v2/footer-comments/555",
            ]
        );
        for (request, adf) in &sent {
            assert_eq!(
                adf.matches("UNKNOWN_MEDIA_ID").count(),
                2,
                "{request}: {adf}"
            );
        }
    }

    #[test]
    fn a_page_change_keeps_what_it_did_under_a_small_cap() {
        // rust-works/jiraiya#568.
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let _cap = cap_responses_at(1);
        let text = "warning: a\nwarning: b\nUpdated 1\nTitle: warning: c".to_string();

        let done = change_result(false, text.clone());
        assert_eq!(
            cut_answer(&done),
            "\n\n[output truncated]\nUpdated 1\nTitle: warning: c"
        );
        let preview = change_result(true, text);
        assert_eq!(cut_answer(&preview), "w\n\n[output truncated]");

        // A warning that quotes a response body of several lines stays one.
        let warned = warning_lines(&["not read: {\r\n  oops\n}".to_string()]);
        assert_eq!(warned, "warning: not read: {    oops }\n");
        let done = change_result(false, warned + "Restored 1");
        assert_eq!(cut_answer(&done), "\n\n[output truncated]\nRestored 1");
    }

    /// Issue rust-works/jiraiya#633: each tool that sends a comment refuses a
    /// blank body, naming the parameter or file, before any request.
    #[tokio::test(flavor = "current_thread")]
    async fn comment_tools_refuse_a_blank_body_before_any_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blank.md");
        std::fs::write(&file, "\n  \n").unwrap();
        let path = file.to_str().unwrap();
        let tools = JiraiyaServer::new();

        for (body, input) in [
            (
                serde_json::json!({"content": "  \n"}),
                "`content`".to_string(),
            ),
            (
                serde_json::json!({"content_path": path}),
                format!("the `content_path` file {path}"),
            ),
        ] {
            let params = |extra: serde_json::Value| {
                let mut params = body.clone();
                for (key, value) in extra.as_object().unwrap() {
                    params[key] = value.clone();
                }
                params
            };
            let add = tools
                .confluence_comment_add(Parameters(
                    serde_json::from_value(params(serde_json::json!({"id": "12345"}))).unwrap(),
                ))
                .await;
            let inline = tools
                .confluence_comment_add_inline(Parameters(
                    serde_json::from_value(params(
                        serde_json::json!({"id": "12345", "anchor_text": "x"}),
                    ))
                    .unwrap(),
                ))
                .await;
            let reply = tools
                .confluence_comment_reply(Parameters(
                    serde_json::from_value(params(
                        serde_json::json!({"comment_id": "555", "kind": "footer"}),
                    ))
                    .unwrap(),
                ))
                .await;
            let edit = tools
                .confluence_comment_edit(Parameters(
                    serde_json::from_value(params(
                        serde_json::json!({"comment_id": "555", "kind": "footer"}),
                    ))
                    .unwrap(),
                ))
                .await;
            for result in [add, inline, reply, edit] {
                let err = result.unwrap_err();
                assert_eq!(
                    err.message,
                    format!(
                        "The comment body from {input} is blank: it holds no text or other \
                         content, so nothing was sent"
                    )
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Issue rust-works/jiraiya#636: the replies a delete leaves are listed
    /// before what was deleted, and the cap cuts that list, not the record.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_comment_delete_keeps_what_was_deleted() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_thread(&srv, "footer", "555", &["556"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let _cap = cap_responses_at(20);
        let result = make_server()
            .confluence_comment_delete(Parameters(ConfluenceCommentDeleteParams {
                dry_run: false,
                comment_id: "555".to_string(),
                kind: "footer".to_string(),
                orphan_replies: true,
                confirm: true,
            }))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&result),
            "\n\n[output truncated]\nok: true\nmessage: Comment 555 deleted.\nid: \"555\""
        );
    }

    /// Issue rust-works/jiraiya#636: the cap cuts only the finished task of a
    /// tree copy, whose ID and failure come first.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_tree_copy_keeps_the_task_id_and_the_failure() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        mount_tree_copy(
            &srv,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": ""}),
            Some(serde_json::json!({
                "id": "777", "finished": true, "successful": false, "percentageComplete": 50,
                "errors": [{"translation": "Permission denied"}]
            })),
        )
        .await;
        let _env = EnvGuard::set(&srv.uri());
        let _cap = cap_responses_at(20);
        let result = make_server()
            .confluence_copy(Parameters(tree_params()))
            .await
            .unwrap();
        let answer = cut_answer(&result);
        assert_eq!(
            answer,
            "---\ntask_id: \"777\"\nfailure: \"Confluence task 777 failed: Permission denied\"\n\n\n\
             [output truncated]"
        );
    }

    /// Issue rust-works/jiraiya#636: the answers of the writes that were capped
    /// as reads are whole.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_confluence_confirmation_is_whole() {
        use crate::mcp::truncate::capping::{cap_responses_at, texts};
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "999", "title": "Copy"})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let _cap = cap_responses_at(1);
        let result = make_server()
            .confluence_copy(Parameters(ConfluenceCopyParams {
                page_id: "12345".to_string(),
                parent_id: Some("67890".to_string()),
                title: Some("Copy".to_string()),
                ..ConfluenceCopyParams::default()
            }))
            .await
            .unwrap();
        let answer = texts(&result);
        assert_eq!(answer.len(), 1, "{answer:?}");
        assert!(answer[0].contains("id: \"999\""), "{answer:?}");
    }

    const ACCESS_ACCOUNT: &str = "000000000000000000000abc";

    /// Page 123 with general access `state`, listing the test user with
    /// `operations`, and taking every write.
    async fn access_site(state: &str, operations: &[&str]) -> wiremock::MockServer {
        let srv = wiremock::MockServer::start().await;
        let entries: Vec<serde_json::Value> = operations
            .iter()
            .map(|operation| {
                serde_json::json!({
                    "operation": operation,
                    "principal": {"principalType": "user", "principalId": ACCESS_ACCOUNT},
                })
            })
            .collect();
        for (verb, resource, response) in [
            (
                "GET",
                "restriction-state",
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"state": state})),
            ),
            (
                "PUT",
                "restriction-state",
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"state": "EDIT_RESTRICTED"})),
            ),
            (
                "GET",
                "permissions",
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": entries})),
            ),
            (
                "POST",
                "permissions",
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "_links": {}})),
            ),
            (
                "DELETE",
                "permissions",
                wiremock::ResponseTemplate::new(204),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method(verb))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/pages/123/{resource}"
                )))
                .respond_with(response)
                .mount(&srv)
                .await;
        }
        srv
    }

    fn access_api(srv: &wiremock::MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&srv.uri(), "u@t.com", "tok").unwrap())
    }

    /// The method of each request that changes the site.
    async fn access_writes(srv: &wiremock::MockServer) -> Vec<String> {
        srv.received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.method.to_string())
            .filter(|method| method != "GET")
            .collect()
    }

    #[tokio::test]
    async fn setting_general_access_needs_confirmation_and_previews() {
        let srv = access_site("OPEN", &[]).await;
        let api = access_api(&srv);

        let refused = set_general_access_result(&api, "123", "edit-restricted", false, false)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("`confirm: true`"), "{refused}");
        assert!(srv.received_requests().await.unwrap().is_empty());
        let invalid = set_general_access_result(&api, "123", "private", true, false)
            .await
            .unwrap_err();
        assert!(
            invalid.to_string().contains("Invalid general access"),
            "{invalid}"
        );

        let preview = set_general_access_result(&api, "123", "edit-restricted", false, true)
            .await
            .unwrap();
        for part in [
            "dry_run: true",
            "would change from open to edit-restricted",
            "method: PUT",
            "path: /wiki/api/v2/pages/123/restriction-state",
            "state: EDIT_RESTRICTED",
        ] {
            assert!(preview.contains(part), "{part}: {preview}");
        }
        assert!(access_writes(&srv).await.is_empty());

        let done = set_general_access_result(&api, "123", "edit-restricted", true, false)
            .await
            .unwrap();
        for part in [
            "status: ok",
            "type: page",
            "general_access: edit-restricted",
            "previous: open",
        ] {
            assert!(done.contains(part), "{part}: {done}");
        }
        assert_eq!(access_writes(&srv).await, ["PUT"]);
    }

    #[tokio::test]
    async fn setting_the_general_access_there_is_sends_nothing() {
        let srv = access_site("OPEN", &[]).await;
        let api = access_api(&srv);

        for (dry_run, tail) in [
            (false, "nothing was changed"),
            (true, "nothing would change"),
        ] {
            let out = set_general_access_result(&api, "123", "open", true, dry_run)
                .await
                .unwrap();
            assert!(out.contains("changed: false"), "{out}");
            assert!(out.contains(tail), "{out}");
        }
        assert!(access_writes(&srv).await.is_empty());
    }

    #[tokio::test]
    async fn an_access_grant_reports_what_was_there_and_whether_it_counts() {
        let srv = access_site("OPEN", &["update"]).await;
        let api = access_api(&srv);

        let changed = grant_access_result(&api, "123", "read", Some(ACCESS_ACCOUNT), None)
            .await
            .unwrap();
        for part in [
            "status: ok",
            "previous:",
            "- update",
            "General access is open",
        ] {
            assert!(changed.contains(part), "{part}: {changed}");
        }
        let same = grant_access_result(&api, "123", "update", Some(ACCESS_ACCOUNT), None)
            .await
            .unwrap();
        for part in ["changed: false", "already lists user"] {
            assert!(same.contains(part), "{part}: {same}");
        }
        assert_eq!(access_writes(&srv).await, ["POST"]);

        let srv = access_site("VIEW_RESTRICTED", &[]).await;
        let new = grant_access_result(&access_api(&srv), "123", "read", Some(ACCESS_ACCOUNT), None)
            .await
            .unwrap();
        assert_eq!(new.trim_end(), "---\nstatus: ok");
    }

    #[tokio::test]
    async fn an_access_revocation_needs_confirmation_and_previews() {
        let srv = access_site("OPEN", &["read"]).await;
        let api = access_api(&srv);
        let revoke = |confirm, dry_run| {
            revoke_access_result(&api, "123", Some(ACCESS_ACCOUNT), None, confirm, dry_run)
        };

        let refused = revoke(false, false).await.unwrap_err();
        assert!(refused.to_string().contains("`confirm: true`"), "{refused}");
        assert!(srv.received_requests().await.unwrap().is_empty());
        let preview = revoke(false, true).await.unwrap();
        for part in [
            "listed with read, would be removed",
            "method: DELETE",
            "/wiki/api/v2/pages/123/permissions?principal-type=user&principal-id=",
        ] {
            assert!(preview.contains(part), "{part}: {preview}");
        }
        assert!(access_writes(&srv).await.is_empty());
        let done = revoke(true, false).await.unwrap();
        assert!(done.contains("removed:"), "{done}");
        assert_eq!(access_writes(&srv).await, ["DELETE"]);
    }

    #[tokio::test]
    async fn revoking_one_not_listed_sends_nothing() {
        let srv = access_site("OPEN", &[]).await;
        let api = access_api(&srv);

        for (dry_run, tail) in [
            (false, "nothing was removed"),
            (true, "nothing would be removed"),
        ] {
            let out = revoke_access_result(&api, "123", Some(ACCESS_ACCOUNT), None, true, dry_run)
                .await
                .unwrap();
            assert!(out.contains("changed: false"), "{out}");
            assert!(out.contains(tail), "{out}");
        }
        assert!(access_writes(&srv).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_access_handlers_answer() {
        let _lock = env_lock();
        let srv = access_site("OPEN", &["read"]).await;
        mount_devs_group(&srv).await;
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();

        let results = [
            server
                .confluence_access_get(Parameters(ConfluenceAccessGetParams {
                    content_id: "123".to_string(),
                }))
                .await
                .unwrap(),
            server
                .confluence_access_set(Parameters(ConfluenceAccessSetParams {
                    content_id: "123".to_string(),
                    general_access: "edit-restricted".to_string(),
                    confirm: true,
                    dry_run: false,
                }))
                .await
                .unwrap(),
            server
                .confluence_access_grant(Parameters(ConfluenceAccessGrantParams {
                    content_id: "123".to_string(),
                    operation: "update".to_string(),
                    account_id: None,
                    group: Some("devs".to_string()),
                }))
                .await
                .unwrap(),
            server
                .confluence_access_revoke(Parameters(ConfluenceAccessRevokeParams {
                    content_id: "123".to_string(),
                    account_id: Some(ACCESS_ACCOUNT.to_string()),
                    group: None,
                    confirm: true,
                    dry_run: false,
                }))
                .await
                .unwrap(),
        ];

        for (result, part) in results.iter().zip([
            "general_access: open",
            "previous: open",
            "name: devs",
            "- read",
        ]) {
            assert!(!result.is_error.unwrap_or(false), "{part}");
            let text = text_content(result);
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(access_writes(&srv).await, ["PUT", "POST", "DELETE"]);
    }

    fn noted_write(content: &str, message: &str, dry_run: bool) -> ConfluenceWriteParams {
        ConfluenceWriteParams {
            version_message: Some(message.to_string()),
            ..media_write(content, false, dry_run)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_stores_the_version_message_even_when_nothing_else_changes() {
        // Issue rust-works/jiraiya#509.
        let _lock = env_lock();
        for dry_run in [true, false] {
            let (srv, _env) = mock_unchanged_page().await;
            let result = make_server()
                .confluence_write(Parameters(noted_write("Same body", "Reviewed", dry_run)))
                .await
                .unwrap();
            let text = &result.content[0].as_text().unwrap().text;
            let sent = crate::test_support::put_bodies(&srv).await;
            if dry_run {
                assert!(sent.is_empty());
                assert!(text.contains("message: Reviewed"), "{text}");
            } else {
                assert_eq!(
                    sent[0]["version"],
                    serde_json::json!({"number": 4, "message": "Reviewed"})
                );
                assert!(text.starts_with("Updated 12345"), "{text}");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_says_when_the_version_message_was_not_recorded() {
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        crate::test_support::mount_kept_version(&srv, "pages", "12345", 3).await;
        let result = make_server()
            .confluence_write(Parameters(noted_write("Same body", "Reviewed", false)))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(
            text.ends_with("it is still at version 3. The version message was not recorded."),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_refuses_a_blank_version_message_before_any_request() {
        let _lock = env_lock();
        let (srv, _env) = mock_empty_page().await;
        let err = make_server()
            .confluence_write(Parameters(noted_write("Body", " ", false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("is blank"), "{}", err.message);
        assert!(srv.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_warns_that_a_draft_keeps_no_version_message() {
        let _lock = env_lock();
        let (srv, _env) = mock_empty_page().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                crate::test_support::content_answer(
                    "12345",
                    "98765",
                    ("draft", 1),
                    "Old",
                    &crate::test_support::paragraph_body("Old body."),
                ),
            ))
            .with_priority(1)
            .mount(&srv)
            .await;
        let result = make_server()
            .confluence_write(Parameters(noted_write("Body", "Why", false)))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(
            text.contains("is a draft, which has no version history"),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_does_not_write_an_unchanged_draft_for_a_message() {
        let _lock = env_lock();
        let (srv, _env) = mock_unchanged_page().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                crate::test_support::content_answer(
                    "12345",
                    "98765",
                    ("draft", 1),
                    "Old",
                    &crate::test_support::paragraph_body("Same body"),
                ),
            ))
            .with_priority(1)
            .mount(&srv)
            .await;
        let result = make_server()
            .confluence_write(Parameters(noted_write("Same body", "Why", false)))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(
            text.contains("is a draft, which has no version history"),
            "{text}"
        );
        assert!(
            text.ends_with("set `allow_unchanged: true`. The version message was not recorded."),
            "{text}"
        );
        assert!(crate::test_support::put_bodies(&srv).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_write_dry_run_without_credentials_shows_the_version_message() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let result = make_server()
            .confluence_write(Parameters(noted_write("Body", "Why", true)))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("message: Why"), "{text}");
        assert!(!text.contains("number:"), "{text}");
    }

    // ── Subtree delete (`recursive: true`) ─────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_delete_recursive_guards_run_before_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        // Missing confirm: true (checked before credentials and before expected_count).
        let err = run_confluence_delete(&ConfluenceDeleteParams {
            id: "100".to_string(),
            recursive: true,
            ..Default::default()
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("pass `confirm: true`"), "{err}");

        // Conflict with purge / draft.
        for (purge, draft) in [(Some(true), None), (None, Some(true))] {
            let err = run_confluence_delete(&ConfluenceDeleteParams {
                id: "100".to_string(),
                confirm: true,
                recursive: true,
                purge,
                draft,
                ..Default::default()
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("cannot be combined"), "{err}");
        }

        // Missing expected_count on confirmed call.
        let err = run_confluence_delete(&ConfluenceDeleteParams {
            id: "100".to_string(),
            confirm: true,
            recursive: true,
            ..Default::default()
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("without `expected_count`"), "{err}");

        // expected_count without recursive: true.
        let err = run_confluence_delete(&ConfluenceDeleteParams {
            id: "100".to_string(),
            confirm: true,
            expected_count: Some(1),
            ..Default::default()
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("only used with `recursive: true`"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_delete_recursive_dry_run_and_confirmed_preserve_record_under_cap() {
        let _lock = env_lock();
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100",
                    "title": "Root",
                    "status": "current",
                    "spaceId": "98765",
                    "parentId": "50",
                    "parentType": "page"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "ENG",
                    "homepageId": "1"
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "200", "type": "folder", "title": "Specs", "status": "current"}
                    ]
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/folders/200/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "300", "type": "page", "title": "Leaf", "status": "current"}
                    ]
                })),
            )
            .mount(&srv)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/300/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&srv)
            .await;
        let _env = EnvGuard::set(&srv.uri());
        let server = make_server();

        // Dry run returns count, items and requests without sending DELETE.
        let preview = server
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "100".to_string(),
                recursive: true,
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        let preview_yaml: serde_json::Value =
            serde_norway::from_str(&result_text(&preview)).unwrap();
        assert_eq!(preview_yaml["dry_run"], true);
        assert_eq!(preview_yaml["count"], 3);
        assert_eq!(preview_yaml["items"][0]["id"], "300");
        assert_eq!(
            preview_yaml["requests"][0]["path"],
            "/wiki/api/v2/pages/300"
        );
        assert_eq!(
            preview_yaml["requests"][1]["path"],
            "/wiki/api/v2/folders/200"
        );
        assert_eq!(
            preview_yaml["requests"][2]["path"],
            "/wiki/api/v2/pages/100"
        );
        assert!(crate::test_support::writes_sent(&srv).await.is_empty());

        // Dry run with mismatched expected_count fails.
        let bad_preview = server
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "100".to_string(),
                recursive: true,
                expected_count: Some(9),
                dry_run: true,
                ..Default::default()
            }))
            .await;
        assert!(bad_preview.is_err());

        // Confirmed delete trashes bottom-up and preserves ids/count under a small response cap.
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&srv)
            .await;
        let _cap = crate::mcp::truncate::capping::cap_responses_at(20);
        let done = server
            .confluence_delete(Parameters(ConfluenceDeleteParams {
                id: "100".to_string(),
                confirm: true,
                recursive: true,
                expected_count: Some(3),
                ..Default::default()
            }))
            .await
            .unwrap();
        let cut = crate::mcp::truncate::capping::cut_answer(&done);
        assert!(cut.contains("root_id: '100'"), "{cut}");
        assert!(cut.contains("count: 3"), "{cut}");
        assert!(cut.contains("- '300'"), "{cut}");
        assert!(!cut.contains("results:\n"), "{cut}");

        let sent_deletes: Vec<String> = srv
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            sent_deletes,
            [
                "/wiki/api/v2/pages/300",
                "/wiki/api/v2/folders/200",
                "/wiki/api/v2/pages/100",
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_delete_recursive_shortens_error_and_handles_cancellation() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100", "title": "Root", "status": "current", "spaceId": "98765"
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
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let long_body = "x".repeat(5000);
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/100"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string(long_body))
            .mount(&server)
            .await;

        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let yaml = subtree_delete_yaml(&api, "100", Some(1), false)
            .await
            .unwrap();
        let report: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(report["ids"]["failed"], serde_json::json!(["100"]));
        assert!(report["results"][0]["detail"].as_str().unwrap().len() < 2100);

        // Cancelled while reading drops before submitting.
        let err = crate::mcp::cancel::with_task_call(
            TaskCall::with_token(crate::atlassian::interrupt::test_support::cancelled()),
            subtree_delete_yaml(&api, "100", Some(1), false),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("before anything was submitted"),
            "{err}"
        );

        // Dry run refusal wraps context cleanly.
        let trashed_srv = delete_dry_run_site("trashed").await;
        let trashed_api =
            ConfluenceApi::new(AtlassianClient::new(&trashed_srv.uri(), "u@t.com", "tok").unwrap());
        let dry_err = subtree_delete_yaml(&trashed_api, "12345", None, true)
            .await
            .unwrap_err();
        assert!(
            format!("{dry_err:#}").contains("Deleting the subtree of page 12345 would be refused"),
            "{dry_err:#}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_permissions_handler_checks_page_and_space_and_rejects_invalid_target() {
        let srv = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/operations",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "operations": [
                        {"operation": "read", "targetType": "page"},
                        {"operation": "update", "targetType": "page"}
                    ]
                })),
            )
            .mount(&srv)
            .await;

        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &srv.uri(),
            "u@t.com",
            "tok",
        );
        let result = make_server()
            .confluence_permissions(Parameters(ConfluencePermissionsParams {
                content_id: Some("12345".to_string()),
                space: None,
                operations: Some(vec!["update".to_string(), "delete".to_string()]),
            }))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("target_type: page"), "{text}");
        assert!(text.contains("all_allowed: false"), "{text}");
        assert!(text.contains("operation: update"), "{text}");

        let err = make_server()
            .confluence_permissions(Parameters(ConfluencePermissionsParams {
                content_id: None,
                space: None,
                operations: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("content ID or a space"), "{err:?}");
    }

    // ── upload_images checks before uploading (issue #891) ──────────

    /// Calls `tool` with `params` against the image upload fixture, `BODY` in
    /// them replaced by the path of a body file holding `content`; returns
    /// whether it failed and the writes it made.
    #[allow(clippy::future_not_send)]
    async fn call_uploading(
        tool: &str,
        mut params: serde_json::Value,
        content: &str,
    ) -> (bool, Vec<String>) {
        use crate::test_support::image_upload;

        let server = image_upload::confluence().await;
        image_upload::add_blog_post(&server).await;
        let (_dir, file) = image_upload::body_file(&content.replace("INSTANCE", &server.uri()));
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        for value in params.as_object_mut().unwrap().values_mut() {
            if value == "BODY" {
                *value = file.clone().into();
            }
        }
        params["upload_images"] = true.into();
        let tools = JiraiyaServer::new();
        let result = match tool {
            "confluence_write" => {
                tools
                    .confluence_write(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            "confluence_blog_write" => {
                tools
                    .confluence_blog_write(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            "confluence_comment_reply" => {
                tools
                    .confluence_comment_reply(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            "confluence_comment_add" => {
                tools
                    .confluence_comment_add(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
            "confluence_comment_add_inline" => {
                tools
                    .confluence_comment_add_inline(Parameters(
                        serde_json::from_value(params).unwrap(),
                    ))
                    .await
            }
            _ => {
                tools
                    .confluence_comment_edit(Parameters(serde_json::from_value(params).unwrap()))
                    .await
            }
        };
        (result.is_err(), image_upload::writes(&server).await)
    }

    const UPLOADING_POST: &str = "---\ntype: confluence\ncontent_type: blogpost\ninstance: INSTANCE\npage_id: '777'\ntitle: My Post\nspace_key: ENG\nversion: 3\n---\n\n![s](shot.png)\n";

    const UPLOADING_DOCUMENT: &str = "---\ntype: confluence\ninstance: INSTANCE\npage_id: '12345'\ntitle: My Page\nspace_key: ENG\nversion: 3\n---\n\n![s](shot.png)\n";

    /// The tool error of an upload that fails part way names the files it
    /// left on the page.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn a_failed_upload_names_the_files_it_left_on_the_page() {
        use crate::test_support::image_upload;

        let server = image_upload::confluence().await;
        image_upload::refuse_upload_of(&server, "b.png").await;
        let content = UPLOADING_DOCUMENT.replace("INSTANCE", &server.uri());
        let (dir, file) = image_upload::body_file(&format!("{content}\n![b](b.png)\n"));
        std::fs::write(dir.path().join("b.png"), b"png").unwrap();
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let params = serde_json::json!({
            "id": "12345", "content_path": file, "upload_images": true
        });

        let error = JiraiyaServer::new()
            .confluence_write(Parameters(serde_json::from_value(params).unwrap()))
            .await
            .unwrap_err();

        assert!(error.message.contains("shot.png (id att1)"), "{error:?}");
        assert!(error.message.contains("refused by the site"), "{error:?}");
        assert_eq!(image_upload::writes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn refused_writes_with_images_upload_nothing() {
        use crate::test_support::image_upload::INVALID_BODY;

        let good = "![s](shot.png)\n";
        let invalid = format!("![s](shot.png)\n\n{INVALID_BODY}\n");
        let stale = UPLOADING_DOCUMENT.replace("version: 3", "version: 2");
        let other = UPLOADING_DOCUMENT.replace("'12345'", "'999'");
        let stale_post = UPLOADING_POST.replace("version: 3", "version: 2");
        let reply = |comment_id: &str, kind: &str| {
            serde_json::json!({
                "comment_id": comment_id, "kind": kind, "page_id": "12345",
                "content_path": "BODY"
            })
        };
        let write = serde_json::json!({"id": "12345", "content_path": "BODY"});
        let edit = serde_json::json!({
            "comment_id": "555", "kind": "footer", "page_id": "12345",
            "content_path": "BODY", "expected_version": 1
        });
        let cases = [
            ("confluence_write", write.clone(), invalid.as_str()),
            ("confluence_write", write.clone(), stale.as_str()),
            ("confluence_write", write, other.as_str()),
            (
                "confluence_comment_add",
                serde_json::json!({"id": "12345", "content_path": "BODY"}),
                invalid.as_str(),
            ),
            (
                "confluence_comment_add",
                serde_json::json!({"id": "12345", "blog": true, "content_path": "BODY"}),
                good,
            ),
            (
                "confluence_comment_add_inline",
                serde_json::json!({"id": "12345", "anchor_text": "missing", "content_path": "BODY"}),
                good,
            ),
            ("confluence_comment_edit", edit, good),
            (
                "confluence_blog_write",
                serde_json::json!({"id": "777", "content_path": "BODY"}),
                invalid.as_str(),
            ),
            (
                "confluence_blog_write",
                serde_json::json!({"id": "777", "content_path": "BODY"}),
                stale_post.as_str(),
            ),
            (
                "confluence_comment_reply",
                reply("555", "footer"),
                invalid.as_str(),
            ),
            ("confluence_comment_reply", reply("999", "footer"), good),
            ("confluence_comment_reply", reply("555", "inline"), good),
            (
                "confluence_comment_reply",
                serde_json::json!({"comment_id": "555", "kind": "footer", "content_path": "BODY"}),
                good,
            ),
        ];
        for (tool, params, content) in cases {
            let (failed, writes) = call_uploading(tool, params.clone(), content).await;
            assert!(failed, "{tool} {params}");
            assert!(writes.is_empty(), "{tool} {params}: {writes:?}");
        }
    }

    #[tokio::test]
    async fn accepted_writes_with_images_upload_then_write() {
        let good = "![s](shot.png)\n";
        let cases = [
            (
                "confluence_write",
                serde_json::json!({"id": "12345", "content_path": "BODY"}),
                UPLOADING_DOCUMENT,
                "PUT /wiki/api/v2/pages/12345",
            ),
            (
                "confluence_comment_add",
                serde_json::json!({"id": "12345", "content_path": "BODY"}),
                good,
                "POST /wiki/api/v2/footer-comments",
            ),
            (
                "confluence_comment_add_inline",
                serde_json::json!({"id": "12345", "anchor_text": "anchor", "content_path": "BODY"}),
                good,
                "POST /wiki/api/v2/inline-comments",
            ),
            (
                "confluence_comment_edit",
                serde_json::json!({
                    "comment_id": "555", "kind": "footer", "page_id": "12345",
                    "content_path": "BODY"
                }),
                good,
                "PUT /wiki/api/v2/footer-comments/555",
            ),
            (
                "confluence_comment_reply",
                serde_json::json!({
                    "comment_id": "555", "kind": "footer", "page_id": "12345",
                    "content_path": "BODY"
                }),
                good,
                "POST /wiki/api/v2/footer-comments",
            ),
        ];
        for (tool, params, content, write) in cases {
            let (failed, writes) = call_uploading(tool, params, content).await;
            assert!(!failed, "{tool}");
            assert_eq!(
                writes,
                ["POST /wiki/rest/api/content/12345/child/attachment", write],
                "{tool}"
            );
        }

        let params = serde_json::json!({"id": "777", "content_path": "BODY"});
        let (failed, writes) =
            call_uploading("confluence_blog_write", params, UPLOADING_POST).await;
        assert!(!failed);
        assert_eq!(
            writes,
            [
                "POST /wiki/rest/api/content/777/child/attachment",
                "PUT /wiki/api/v2/blogposts/777",
            ]
        );
    }

    /// A dry run of `confluence_blog_write` with `upload_images` says what it
    /// would upload, and uploads and writes nothing.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn a_blog_write_dry_run_uploads_nothing() {
        let params = serde_json::json!({"id": "777", "content_path": "BODY", "dry_run": true});
        let (failed, writes) =
            call_uploading("confluence_blog_write", params, UPLOADING_POST).await;
        assert!(!failed);
        assert!(writes.is_empty(), "{writes:?}");
    }

    /// Issue rust-works/jiraiya#890: `attachment:` references resolve in a
    /// blog post's body and in a reply, without `upload_images`.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn blog_write_and_reply_embed_attachments() {
        use crate::test_support::image_upload::{self, OLD_MEDIA_ID};

        let server = image_upload::confluence().await;
        image_upload::add_blog_post(&server).await;
        image_upload::attach_old_png(&server, "blogposts", "777").await;
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let tools = JiraiyaServer::new();

        let params = serde_json::json!({"id": "777", "content": "![o](attachment:old.png)"});
        let result = tools
            .confluence_blog_write(Parameters(serde_json::from_value(params).unwrap()))
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true));
        let params = serde_json::json!({
            "comment_id": "666", "kind": "footer", "page_id": "777",
            "content": "![o](attachment:att2)"
        });
        let result = tools
            .confluence_comment_reply(Parameters(serde_json::from_value(params).unwrap()))
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true));

        for request in [
            "PUT /wiki/api/v2/blogposts/777",
            "POST /wiki/api/v2/footer-comments",
        ] {
            let adf = image_upload::sent_adf(&server, request).await;
            assert!(adf.contains(OLD_MEDIA_ID), "{request}: {adf}");
            assert!(adf.contains("contentId-777"), "{request}: {adf}");
        }
    }

    /// Issue rust-works/jiraiya#912: `confluence_comment_reply` and
    /// `confluence_comment_edit` refuse a `page_id` that is not the comment's
    /// before they look anything up there or upload to it.
    #[tokio::test]
    #[allow(clippy::future_not_send)]
    async fn comment_tools_embed_only_from_the_comments_page() {
        use crate::test_support::image_upload;

        for (segment, kind, parent) in [
            ("footer-comments", "footer", None),
            ("inline-comments", "inline", None),
            ("footer-comments", "footer", Some("899")),
            ("inline-comments", "inline", Some("899")),
        ] {
            for edit in [false, true] {
                for (content, upload_images) in [
                    ("![o](attachment:old.png)", false),
                    ("![s](shot.png)", true),
                ] {
                    for (page_id, right) in [("12345", true), ("999", false)] {
                        let server = image_upload::confluence().await;
                        image_upload::attach_old_png(&server, "pages", "12345").await;
                        let mut on = serde_json::json!({"pageId": "12345"});
                        if let Some(parent) = parent {
                            on["parentCommentId"] = parent.into();
                        }
                        image_upload::add_comment(&server, segment, "900", on).await;
                        let (_dir, file) = image_upload::body_file(content);
                        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
                            &server.uri(),
                            "u@t.com",
                            "tok",
                        );
                        let params = serde_json::json!({
                            "comment_id": "900", "kind": kind, "page_id": page_id,
                            "content_path": file, "upload_images": upload_images,
                        });
                        let tools = JiraiyaServer::new();
                        let result = if edit {
                            tools
                                .confluence_comment_edit(Parameters(
                                    serde_json::from_value(params).unwrap(),
                                ))
                                .await
                        } else {
                            tools
                                .confluence_comment_reply(Parameters(
                                    serde_json::from_value(params).unwrap(),
                                ))
                                .await
                        };

                        let case = format!("{kind} {parent:?} edit={edit} {content} {page_id}");
                        if right {
                            result.unwrap();
                            let writes = image_upload::writes(&server).await;
                            assert_eq!(
                                writes.len(),
                                1 + usize::from(upload_images),
                                "{case}: {writes:?}"
                            );
                            continue;
                        }
                        assert_eq!(
                            result.unwrap_err().message,
                            "Comment 900 is on page 12345, not 999: to embed images in it, give \
                             12345 as the page ID. Nothing was sent",
                            "{case}"
                        );
                        let sent: Vec<String> = server
                            .received_requests()
                            .await
                            .unwrap()
                            .iter()
                            .map(|r| format!("{} {}", r.method, r.url.path()))
                            .collect();
                        assert_eq!(sent, [format!("GET /wiki/api/v2/{segment}/900")], "{case}");
                    }
                }
            }
        }
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn confluence_write_adds_no_attachment_image_but_keeps_the_one_held() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let stored = crate::test_support::broken_image_body();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "title": "Plan", "status": "current", "spaceId": "1",
                    "version": {"number": 3},
                    "body": {"atlas_doc_format": {"value": stored.to_string()}}
                })),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_sectioned_content(&server, ConfluenceContentType::Page, "12345")
            .await;
        let _env = EnvGuard::set(&server.uri());
        let mut twice = stored.clone();
        let image = twice["content"][0].clone();
        twice["content"].as_array_mut().unwrap().push(image);

        for dry_run in [false, true] {
            let err = run_confluence_write(
                "12345",
                &twice.to_string(),
                ContentFormat::Adf,
                false,
                false,
                dry_run,
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
        assert!(crate::test_support::put_bodies(&server).await.is_empty());

        let mut changed = stored.clone();
        changed["content"][2]["content"][0]["text"] = serde_json::json!("Changed.");
        run_confluence_write(
            "12345",
            &changed.to_string(),
            ContentFormat::Adf,
            false,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn confluence_create_refuses_an_attachment_image_before_any_request() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        let _env = EnvGuard::set(&server.uri());
        for params in [
            serde_json::json!({"space_key": "ENG", "title": "T",
                "content": "![a](attachment:a.png)"}),
            serde_json::json!({"space_key": "ENG", "title": "T", "format": "adf",
                "content": crate::test_support::broken_image_body().to_string()}),
        ] {
            let params: ConfluenceCreateParams = serde_json::from_value(params).unwrap();
            let err = run_confluence_create(&params).await.unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
