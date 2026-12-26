//! MCP tool handlers for Confluence blog posts.
//!
//! Blog posts are read and written like pages, from the blogposts collection,
//! so these tools call the page tools' helpers with
//! [`ConfluenceContentType::BlogPost`]. Each mirrors a `jiraiya confluence blog`
//! command.

use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::cancel::tool_error_or_cancelled;
use super::confluence_storage;
use super::confluence_tools::{
    change_result, check_restore_params, create_content, delete_or_discard, noted_read_result,
    parse_format, publish_text, read_as_of, read_content, read_content_noted,
    refuse_expected_version, restore_text, write_content_with_images, write_storage_tool,
    ConfluenceCreateParams, ConfluenceRestoreParams, ConfluenceWriteParams, DeleteOptions,
    WriteOptions,
};
use super::content_input::require_content_input;
use super::error::tool_error;
use super::output_file::prepare_output_file;
use super::patch_tools::SectionReadParams;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;

// ── Parameter structs ───────────────────────────────────────────────

/// Parameters for the `confluence_blog_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogListParams {
    /// Space key whose blog posts to list (e.g. `ENG`). Omit to list the blog
    /// posts of every space.
    #[serde(default)]
    pub space: Option<String>,
    /// Filter by status: `current`, `trashed` or `deleted` (on Server/Data
    /// Center, `current` or `trashed`), comma-separated for several.
    /// Confluence cannot list drafts.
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
    /// Maximum number of blog posts per response (1-250), 0 for every one.
    /// Defaults to 25.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `confluence_blog_read` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogReadParams {
    /// Confluence blog post ID (e.g., "12345678").
    pub id: String,
    /// Output format: `"jfm"` (default, AI-friendly markdown), `"adf"`
    /// (raw ADF JSON), or `"storage"` (Confluence XHTML storage format).
    /// Cloud gives storage format to read only. On Server and Data Center it
    /// is the one format that works: the body is returned as it is, then the
    /// version, which a write back takes as `expected_version`.
    #[serde(default)]
    pub format: Option<String>,
    /// Read a specific historical version instead of the current head (e.g.
    /// `3`). `confluence_history` with `blog: true` lists them; omit for the
    /// latest.
    #[serde(default)]
    pub version: Option<u32>,
    /// Return the blog post as it shows instead of its source: macros
    /// (includes, excerpts, the table of contents, Jira issues and so on) are
    /// expanded by Confluence and the result is readable markdown. Read-only:
    /// no tool writes it back, so read without it to edit. Cannot be combined
    /// with `format` or `section`. Defaults to false.
    #[serde(default)]
    pub rendered: Option<bool>,
    /// `section`, `level` and `occurrence`: return one section.
    #[serde(flatten)]
    pub section: SectionReadParams,
}

/// Parameters for the `confluence_blog_read_to_file` tool: those of
/// `confluence_blog_read`, plus where to write the result.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogReadToFileParams {
    /// The blog post to read and how, as for `confluence_blog_read`.
    #[serde(flatten)]
    pub read: ConfluenceBlogReadParams,
    /// The file to write the rendered content to (e.g. `~/post.md`). A
    /// relative path resolves against the MCP server's working directory and
    /// a leading `~` against the home directory; the summary's `path` is the
    /// absolute path written. Fails, before fetching, if a file is already
    /// there, unless `overwrite` is true.
    pub output_file: String,
    /// Replaces a file already at `output_file`. Defaults to false.
    #[serde(default)]
    pub overwrite: Option<bool>,
}

/// Parameters for the `confluence_blog_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogCreateParams {
    /// JFM document (YAML frontmatter + markdown body), e.g. the output of
    /// `confluence_blog_read` with the frontmatter edited. `space_key` and
    /// `title` are taken from the frontmatter, or from the parameters below
    /// when it does not say (the frontmatter may be left out altogether), and
    /// the body becomes the blog post's body. A page's document (one with a `page_id` and no
    /// `content_type: blogpost`) is refused, and so is one with a `parent_id`:
    /// a blog post has no parent page. Passing `content` together with `document` is an error.
    /// See resource `jiraiya://specs/jfm`.
    #[serde(default)]
    pub document: Option<String>,
    /// Filesystem path the server reads the JFM `document` from, instead of
    /// `document`. Mutually exclusive with `document`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub document_path: Option<String>,
    /// Target Confluence space key (e.g., `"ENG"`). Required unless `document`
    /// carries a `space_key:`. Overrides frontmatter.
    #[serde(default)]
    pub space_key: Option<String>,
    /// Blog post title. Required unless `document` carries one. Overrides
    /// frontmatter.
    #[serde(default)]
    pub title: Option<String>,
    /// Blog post body. Parsed according to `format`. Required unless
    /// `document` is provided (and rejected when it is). The body alone: one
    /// that opens with JFM frontmatter is refused, so pass a whole document as
    /// `document`.
    ///
    /// For `format = "jfm"` (the default), this is GitHub-style markdown,
    /// NOT Confluence wiki markup. Full reference: MCP resource
    /// `jiraiya://specs/jfm`.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the body from, instead of `content`.
    /// Mutually exclusive with `content`.
    /// A relative path resolves against the MCP server's working directory
    /// and a leading `~` against the home directory.
    #[serde(default)]
    pub content_path: Option<String>,
    /// Format of `content`: `"jfm"` (default markdown), `"adf"` (raw ADF
    /// JSON), or `"storage"` on Confluence Server and Data Center, which sends
    /// `content` as it is and needs `space_key` and `title`.
    /// Ignored for the `document` path (a document is always JFM).
    #[serde(default)]
    pub format: Option<String>,
    /// Creates from a body holding media the new blog post would not show:
    /// media of a stored file, such as a page's attachment, which Confluence
    /// keeps by file name alone (a file of that name uploaded to the blog post
    /// then shows), and media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which it stores as `UNKNOWN_ATTACHMENT`.
    /// Without it such a create (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// When true, validate and return the would-be request (method, path,
    /// body) without creating the blog post. With `format: "storage"` only the
    /// input is checked: nothing is read from the site. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_blog_write` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogWriteParams {
    /// Confluence blog post ID.
    pub id: String,
    /// New body, supplied inline. Mutually exclusive with `content_path`;
    /// exactly one of the two is required.
    ///
    /// For `format = "jfm"` (the default), this is GitHub-style markdown,
    /// NOT Confluence wiki markup. Preserve the `annotation-id` spans and
    /// `localId` attributes from the `confluence_blog_read` output: the spans
    /// anchor inline comments.
    #[serde(default)]
    pub content: Option<String>,
    /// Filesystem path the server reads the body from, instead of `content`.
    /// Mutually exclusive with `content`.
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
    /// (`confluence_blog_read` reports it). The write is refused if the blog
    /// post has changed since.
    #[serde(default)]
    pub expected_version: Option<u32>,
    /// Writes a document whose frontmatter describes other content (a page,
    /// another blog post or another site), applying only its title and body.
    /// Warns if the body carries borrowed `annotation` marks or attachment
    /// media from other content. Without it such a document is refused.
    /// Defaults to `false`.
    #[serde(default)]
    pub allow_mismatch: bool,
    /// Overwrites the blog post even when it has changed since the `version`
    /// in the document's frontmatter. Defaults to `false`.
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
    /// Unchanged media already on the blog post keeps its original
    /// `ri:attachment` from storage format without this parameter; any other
    /// unknown media (and an offline dry run) is refused without it. Defaults
    /// to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Sends the write even when the content has the blog post's own title and
    /// body. Without it such a write is skipped, and the result says so,
    /// unless `version_message` is given. Confluence may accept the sent write
    /// without making a new version, and the result then says that. Defaults
    /// to `false`.
    #[serde(default)]
    pub allow_unchanged: bool,
    /// Writes even though the blog post's draft in the Confluence editor
    /// differs from it, discarding unpublished changes it may hold. Without it
    /// a write (and its dry run) to a published blog post with such a draft is
    /// refused. Defaults to `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// A message to store with the new version, which `confluence_history`
    /// with `blog: true`
    /// shows. A write with one is sent even when the content has the blog post's
    /// own title and body, except to a draft, which keeps no message. Cannot
    /// be blank.
    #[serde(default)]
    pub version_message: Option<String>,
    /// When true, validate, read the blog post to check the content against
    /// it, and return the would-be request without updating it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Uploads the images a local path names in the JFM body (e.g.
    /// `![shot](img/shot.png)`, relative to the `content_path` file's directory)
    /// as attachments of the blog post and embeds them, reusing an attachment
    /// of the same name and size. Only an image file (by extension) inside that
    /// directory is uploaded: an absolute path, a symbolic link or a path
    /// leading out of it is refused. Without it, local image paths are sent as
    /// they are; `![alt](attachment:<id or filename>)` is embedded either way.
    /// Defaults to `false`. A dry run
    /// uploads nothing.
    #[serde(default)]
    pub upload_images: bool,
}

/// Parameters for the `confluence_blog_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogDeleteParams {
    /// Confluence blog post ID.
    pub id: String,
    /// Must be `true` to confirm this destructive operation; without it the
    /// tool refuses. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Deletes the blog post permanently instead of moving it to the trash. A
    /// blog post not yet in the trash is moved there first; one already there
    /// can only be purged. Requires space admin permission.
    #[serde(default)]
    pub purge: Option<bool>,
    /// Discards a draft blog post that has never been published. Confluence
    /// deletes it permanently: it does not go to the trash. Cannot be combined
    /// with `purge`.
    #[serde(default)]
    pub draft: Option<bool>,
    /// Reads the blog post and returns what the delete would do, and the
    /// requests it would send, without deleting anything; fails where the
    /// delete would be refused. Does not need `confirm`. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_blog_publish` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogPublishParams {
    /// Confluence blog post ID.
    pub id: String,
    /// When true, return the would-be request (method, path, body) without
    /// publishing the blog post. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_blog_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceBlogRestoreParams {
    /// Confluence blog post ID.
    pub id: String,
    /// Restores this earlier version of a published blog post, as a new
    /// version. Omit it to restore the blog post from the trash instead.
    #[serde(default)]
    pub version: Option<u32>,
    /// The message of the new version that restoring `version` makes.
    #[serde(default)]
    pub message: Option<String>,
    /// Also restores the title the version had (with `version`). Refused
    /// when another blog post of the space published on the same date holds
    /// that title now. Defaults to `false`, which keeps the current title.
    #[serde(default)]
    pub restore_title: bool,
    /// Restores a `version` that lacks the highlight of open inline comments
    /// the current body has, detaching them from the text: they stay open but
    /// highlight nothing. Without it such a restore is refused, dry run
    /// included. Defaults to `false`.
    #[serde(default)]
    pub detach_comments: bool,
    /// Restores a `version` even though the blog post's draft in the
    /// Confluence editor differs from it, discarding unpublished changes it
    /// may hold. Without it such a restore is refused, dry run included.
    /// Defaults to `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// When true, return the would-be request (method, path, body) without
    /// restoring anything, after the checks the restore makes, inline comments
    /// included. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

impl From<ConfluenceBlogRestoreParams> for ConfluenceRestoreParams {
    fn from(params: ConfluenceBlogRestoreParams) -> Self {
        Self {
            id: params.id,
            version: params.version,
            message: params.message,
            restore_title: params.restore_title,
            detach_comments: params.detach_comments,
            overwrite_editor_draft: params.overwrite_editor_draft,
            dry_run: params.dry_run,
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Lists blog posts, in `space` or across the site, as YAML.
pub async fn list_blog_posts_yaml(
    api: &ConfluenceApi,
    space: Option<&str>,
    status: Option<&str>,
    sort: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
) -> Result<String> {
    let posts = api
        .list_blog_posts_by_key(space, status, sort, cursor, limit)
        .await?;
    to_yaml(&posts)
}

/// The page create parameters that create the blog post `params` describes.
fn create_params(params: ConfluenceBlogCreateParams) -> ConfluenceCreateParams {
    ConfluenceCreateParams {
        document: params.document,
        document_path: params.document_path,
        space_key: params.space_key,
        title: params.title,
        content: params.content,
        content_path: params.content_path,
        parent_id: None,
        format: params.format,
        unlink_media: params.unlink_media,
        dry_run: params.dry_run,
    }
}

/// The page write parameters of a blog post's.
fn write_params(params: ConfluenceBlogWriteParams) -> ConfluenceWriteParams {
    ConfluenceWriteParams {
        id: params.id,
        content: params.content,
        content_path: params.content_path,
        format: params.format,
        expected_version: params.expected_version,
        allow_mismatch: params.allow_mismatch,
        ignore_version: params.ignore_version,
        detach_comments: params.detach_comments,
        unlink_media: params.unlink_media,
        allow_unchanged: params.allow_unchanged,
        overwrite_editor_draft: params.overwrite_editor_draft,
        version_message: params.version_message,
        dry_run: params.dry_run,
        upload_images: params.upload_images,
    }
}

// ── Tool handlers ────────────────────────────────────────────────────

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_blog_tool_router` fn.
#[tool_router(router = confluence_blog_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list blog posts.
    #[tool(
        description = "List Confluence blog posts, in one space (`space`, e.g. \"ENG\") or across \
                       every space, one response per call. Returns summary records: `id`, `title`, \
                       `status`, `spaceId`, `spaceKey` (left out when the space cannot be read), \
                       `authorId`, `createdAt` — no bodies; read one with \
                       `confluence_blog_read`. Optional filters: `status` (`current`, `trashed` or \
                       `deleted`; drafts cannot be listed) and `sort` (e.g. `-created-date`), \
                       passed through to the Confluence v2 API. Pass the returned `next_cursor` \
                       back as `cursor` for the next response. `limit` defaults to 25; `0` returns \
                       every blog post. Mirrors `jiraiya confluence blog list`.",
        annotations(
            title = "List Confluence blog posts",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_list(
        &self,
        Parameters(params): Parameters<ConfluenceBlogListParams>,
    ) -> Result<CallToolResult, McpError> {
        let (client, _url) = create_client().map_err(tool_error)?;
        let api = ConfluenceApi::new(client);
        let yaml = list_blog_posts_yaml(
            &api,
            params.space.as_deref(),
            params.status.as_deref(),
            params.sort.as_deref(),
            params.cursor.as_deref(),
            params.limit.unwrap_or(25),
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: fetch a blog post as JFM markdown (default) or ADF JSON.
    #[tool(
        description = "Fetch a Confluence blog post by numeric ID. Returns JFM markdown by default \
                       (the form to edit and feed back to `confluence_blog_write`), whose \
                       frontmatter says `content_type: blogpost` so that the document cannot be \
                       written to a page by mistake. Preserve its `annotation-id` spans and \
                       `localId` attributes when editing: the spans anchor inline comments. Pass format=\"adf\" for the raw ADF \
                       JSON, or format=\"storage\" for the raw Confluence XHTML storage format \
                       (Cloud gives it to read only, cut off at the response size limit; on Server and Data Center it is the one format that works, returned whole with its version, and the write tool takes it back). Pass `version` to read that historical version instead of the latest. \
                       Pass `section` (with `level`/`occurrence`) to read only the section under \
                       a heading, which `confluence_blog_patch` takes back, edited, as `content`, \
                       and `confluence_blog_write` refuses. \
                       Pass `rendered: true` to see what the blog post shows, with macros \
                       expanded by Confluence into readable markdown: a read-only document that \
                       no write accepts, cut off at the response size limit. The server looks up \
                       and adds the details of single Jira issues (when `jira_read` is exposed) and \
                       the pages of page trees. \
                       The whole document is otherwise returned inline; for a blog post too large for \
                       that, `confluence_blog_read_to_file` writes it to a file instead. Use \
                       `confluence_read` for a page. Mirrors \
                       `jiraiya confluence blog read`.",
        annotations(
            title = "Read Confluence blog post",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_read(
        &self,
        Parameters(params): Parameters<ConfluenceBlogReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let read_as = read_as_of(
            params.format.as_deref(),
            params.rendered,
            &params.section,
            &self.tool_access,
        )
        .map_err(tool_error)?;
        let (text, note) = read_content_noted(
            ConfluenceContentType::BlogPost,
            &params.id,
            read_as.clone(),
            None,
            params.version,
        )
        .await
        .map_err(tool_error)?;
        Ok(noted_read_result(&read_as, text, note))
    }

    /// Tool: fetch a blog post into a local file.
    #[tool(
        description = "Fetch a Confluence blog post as `confluence_blog_read` does (same `id`, \
                       `format`, `version`, `rendered`, `section`, `level` and \
                       `occurrence`) and write it to the local file `output_file` \
                       instead of returning it, for a blog post too large to return inline. \
                       Returns a short YAML summary (path/bytes/format, with the absolute path \
                       written). A leading `~` in `output_file` names the home directory and a \
                       relative path resolves against the server's working directory. An \
                       existing file is refused, before fetching, unless `overwrite` is true. \
                       Mirrors `jiraiya confluence blog read` with its output redirected to a \
                       file.",
        annotations(
            title = "Read Confluence blog post to a file",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_read_to_file(
        &self,
        Parameters(params): Parameters<ConfluenceBlogReadToFileParams>,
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
        let summary = read_content(
            ConfluenceContentType::BlogPost,
            &params.read.id,
            read_as,
            Some(&output_file),
            params.read.version,
        )
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(summary))
    }

    /// Tool: create a new blog post.
    #[tool(
        description = "Create a NEW Confluence blog post (use `confluence_blog_write` to overwrite \
                       an existing one). Builds from explicit `space_key`/`title`/`content`, or \
                       from a full JFM `document` (e.g. the output of `confluence_blog_read`) whose \
                       frontmatter supplies `space_key` and `title`; explicit values override the \
                       frontmatter with a warning. A page's document (with a `page_id` and no \
                       `content_type: blogpost`) is refused, and so is one with a `parent_id`, as \
                       a blog post has no parent page. A `document` whose `instance` names another \
                       site is created with a warning. `content` is the body alone: one that \
                       opens with frontmatter is refused. A body holding media the new blog post \
                       would not show is refused, dry run included, unless \
                       `unlink_media: true`: media of a stored file, as a read of a page holds \
                       (`collection=contentId-...`), since a new blog post has no attachments, \
                       and media whose attachment Confluence cannot find \
                       (`id=UNKNOWN_MEDIA_ID`). To keep stored files, create without that \
                       media and add it with `confluence_blog_write`, which links the \
                       attachment where it is, or set `unlink_media: true` and then upload \
                       files of the same names to the new blog post. The body/document also \
                       accept a path form (`content_path`/`document_path`). The blog post is \
                       published unless the document says `status: draft`. A space holds one \
                       blog post per title a day, so a published blog post's title is looked up among \
                       the blog posts of the day; when that day cannot be told (the site's time zone cannot be \
                       read, or it is nearly midnight there), the title is not checked and the \
                       result carries a warning. Set `dry_run: true` to validate, make the same \
                       checks and \
                       return the request that would be sent without creating it. \
                       Returns the new blog post's ID. On Confluence Server and Data Center pass `format: \"storage\"` with `space_key`, `title` and `content`, which is sent as it is; a dry run then checks only the input and reads nothing from the site. \
                       Mirrors `jiraiya confluence blog create`.",
        annotations(
            title = "Create Confluence blog post",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_create(
        &self,
        Parameters(params): Parameters<ConfluenceBlogCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let dry_run = params.dry_run;
        let text = create_content(ConfluenceContentType::BlogPost, &create_params(params))
            .await
            .map_err(tool_error)?;
        Ok(change_result(dry_run, text))
    }

    /// Tool: update a blog post's body (and optionally title).
    #[tool(
        description = "Overwrite an EXISTING Confluence blog post's body (identified by `id`) from \
                       JFM markdown (default) or raw ADF JSON. This fully replaces the body. \
                       DATA LOSS: keep the `annotation-id` spans from `confluence_blog_read`: a \
                       body that drops the span of an open inline comment would detach it, so it \
                       is refused unless `detach_comments: true`. A comment made after the \
                       document was read (not in its `comment_markers`, which keep as read) keeps \
                       its highlight when the text it is on and around has not changed. Unchanged media on the blog \
                       post whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`, as \
                       when it is in the trash) keeps its original `ri:attachment` from storage \
                       format; any other unknown media is refused, dry run included, unless \
                       `unlink_media: true`, as Confluence would store each as \
                       `UNKNOWN_ATTACHMENT`. Confluence \
                       overwrites the blog post's draft in its editor with what is written: a \
                       write to a published blog post whose draft differs from it, and may hold \
                       unpublished changes, is refused, dry run included, unless \
                       `overwrite_editor_draft: true` (ask the user first). Provide the body as \
                       `content` OR `content_path`, not both. In JFM content, \
                       `![alt](attachment:<id or filename>)` embeds an attachment of the blog \
                       post as an image, and `upload_images: true` uploads and embeds images \
                       given by a local path (relative to `content_path`'s directory; not in a \
                       dry run), as for `confluence_comment_add`. JFM content that opens with a `---` \
                       line is a document whose frontmatter is checked against the blog post: a \
                       page's document (one with a `page_id` and no `content_type: blogpost`), or \
                       one for another blog post or site, is refused unless `allow_mismatch: true`; \
                       a changed `space_key` or `status` is an error; and the frontmatter \
                       `version` is an optimistic lock (`ignore_version: true` overwrites a newer \
                       version). A draft is updated as a draft. Content with the blog post's own \
                       title and body is not written (`allow_unchanged: true` sends it anyway). \
                       `version_message` is stored with the new version; a write with one is \
                       sent even when nothing else changes, except to a draft, which keeps no \
                       message. \
                       When Confluence accepts a write but makes no new version, the result says \
                       which version the blog post is still at. Set `dry_run: true` to validate, \
                       read the blog post and return the request that would be sent, under \
                       an `outcome` of `would update v6 -> v7`, `would update draft (no new \
                       version)`, `no changes` (with no request) or `unknown` (no \
                       credentials to read with). On Confluence Server and Data Center pass `format: \"storage\"` with `expected_version` (or `ignore_version: true`): the body is sent as it is. \
                       Mirrors \
                       `jiraiya confluence blog write --force`.",
        annotations(
            title = "Overwrite Confluence blog post",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_write(
        &self,
        Parameters(params): Parameters<ConfluenceBlogWriteParams>,
    ) -> Result<CallToolResult, McpError> {
        if confluence_storage::is_storage(params.format.as_deref()) {
            let dry_run = params.dry_run;
            let text = write_storage_tool(ConfluenceContentType::BlogPost, &write_params(params))
                .await
                .map_err(tool_error)?;
            return Ok(change_result(dry_run, text));
        }
        refuse_expected_version(params.expected_version).map_err(tool_error)?;
        let format = parse_format(params.format.as_deref()).map_err(tool_error)?;
        let content = require_content_input(
            params.content.as_deref(),
            params.content_path.as_deref(),
            "content",
        )
        .map_err(tool_error)?;
        let text = write_content_with_images(
            ConfluenceContentType::BlogPost,
            &params.id,
            content,
            params.content_path.as_deref(),
            params.upload_images,
            format,
            WriteOptions {
                allow_mismatch: params.allow_mismatch,
                ignore_version: params.ignore_version,
                detach_comments: params.detach_comments,
                unlink_media: params.unlink_media,
                allow_unchanged: params.allow_unchanged,
                overwrite_editor_draft: params.overwrite_editor_draft,
                version_message: params.version_message,
                dry_run: params.dry_run,
            },
        )
        .await
        .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: delete a blog post. Destructive — requires `confirm: true`.
    #[tool(
        description = "Delete a Confluence blog post. By default it is moved to the space's trash, \
                       from which it can be restored; set `purge: true` to delete it permanently \
                       instead (requires space admin; a blog post already in the trash can only \
                       be purged). A draft blog post that has never been published is not \
                       deleted but discarded, with `draft: true`: it is deleted permanently and \
                       does not go to the trash. Requires `confirm: true` to prevent accidental \
                       deletions. Set `dry_run: true` (no `confirm` needed) to read the blog post \
                       and return what the delete would do (`outcome`) and the requests it would \
                       send, or the reason it would be refused, without deleting anything. \
                       Mirrors `jiraiya confluence blog delete --force` (and `--draft`, \
                       `--dry-run`).",
        annotations(
            title = "Delete Confluence blog post",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_delete(
        &self,
        Parameters(params): Parameters<ConfluenceBlogDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = delete_or_discard(
            ConfluenceContentType::BlogPost,
            &params.id,
            DeleteOptions {
                confirm: params.confirm,
                purge: params.purge.unwrap_or(false),
                draft: params.draft.unwrap_or(false),
                dry_run: params.dry_run,
            },
        )
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: publish a draft blog post.
    #[tool(
        description = "Publish a Confluence draft blog post that has never been published (one \
                       created with `status: draft`) as version 1. `confluence_blog_write` never \
                       publishes: it updates a draft as a draft. A published blog post is \
                       refused: the API cannot publish its unpublished changes. They must be \
                       published in the Confluence editor after checking them there, as a \
                       change made through the API can leave the editor's draft out of date. A \
                       trashed blog post is refused too, and so is a draft whose title another \
                       blog post of the space published on the same date holds: the date is \
                       today's in the site's time zone, and when it cannot be told the title is \
                       not checked and the result says why in a `warning:` line (a dry run lists \
                       it under its YAML's `warnings`). A draft holding media whose attachment \
                       Confluence cannot find (`id=UNKNOWN_MEDIA_ID`) is refused, as publishing \
                       would unlink them: restore the attachment, or remove the media from the \
                       draft with `confluence_blog_write` (writing it with `unlink_media: true` \
                       does not clear it, and can lose the reference). Set \
                       `dry_run: true` to read the blog post, check its title and return the \
                       request that would be sent (method, path, body) without publishing. \
                       Mirrors `jiraiya confluence blog publish --force` (and `--dry-run`).",
        annotations(
            title = "Publish Confluence blog post draft",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_publish(
        &self,
        Parameters(params): Parameters<ConfluenceBlogPublishParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            let (client, _url) = create_client()?;
            publish_text(
                &ConfluenceApi::new(client),
                ConfluenceContentType::BlogPost,
                &params.id,
                params.dry_run,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: restore a blog post from the trash, or an earlier version.
    #[tool(
        description = "Restore a Confluence blog post. Without `version`, restores a trashed \
                       blog post (one deleted with `confluence_blog_delete`) as it was, at its \
                       old version; a blog post that is not in the trash is refused, and so is \
                       one whose title another blog post of the space published on the same \
                       date has taken since (rename that blog post first, or move it to the \
                       trash). With `version`, restores that earlier version of a \
                       published blog post on the server: Confluence makes a new version holding \
                       that version's body exactly, with `message` as its message, keeping the \
                       current title unless `restore_title: true`, which is refused when another \
                       blog post of the same date holds the old title now. A version whose body \
                       lacks the highlight of an open inline comment would detach the comment \
                       (it stays open but highlights nothing), so it is refused, dry run \
                       included, unless `detach_comments: true`; the result then names them \
                       in `warning:` lines (a dry run lists them under its YAML's `warnings`), \
                       as it does a title it could not check. Restoring a `version` replaces \
                       the body of the blog post's draft in the Confluence editor, so it is also \
                       refused, dry run included, when that draft differs from the blog post and \
                       may hold unpublished changes, unless `overwrite_editor_draft: true` (ask \
                       the user first). Find version numbers with \
                       `confluence_history` and `blog: true`. Set `dry_run: true` to read the \
                       blog post and return the request that would be sent (method, path, body) \
                       without restoring anything. Mirrors `jiraiya confluence blog restore \
                       --force` (and `--dry-run`).",
        annotations(
            title = "Restore Confluence blog post",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_blog_restore(
        &self,
        Parameters(params): Parameters<ConfluenceBlogRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let params = ConfluenceRestoreParams::from(params);
        let dry_run = params.dry_run;
        let text = (async {
            check_restore_params(ConfluenceContentType::BlogPost, &params)?;
            let (client, _url) = create_client()?;
            restore_text(
                &ConfluenceApi::new(client),
                ConfluenceContentType::BlogPost,
                &params,
            )
            .await
        })
        .await
        .map_err(tool_error)?;
        Ok(change_result(dry_run, text))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::mcp::warnings_yaml::parse_with_warnings;

    const ADF: &str = "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Hello\"}]}]}";

    #[tokio::test]
    async fn blog_posts_are_listed_by_space_key_under_a_pat() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/content"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "5", "title": "News", "status": "current"}],
                    "_links": {"next": "/rest/api/content?type=blogpost&start=1"}
                })),
            )
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let yaml = list_blog_posts_yaml(&api, Some("ENG"), None, None, None, 1)
            .await
            .unwrap();
        assert!(yaml.contains("id: \"5\""), "{yaml}");
        assert!(yaml.contains("next_cursor: \"1\""), "{yaml}");
        let request = &server.received_requests().await.unwrap()[0];
        assert_eq!(
            request.url.query(),
            Some("type=blogpost&expand=space,history&limit=1&spaceKey=ENG")
        );
    }

    /// A site with space `ENG` (ID `98765`) and blog post `777` in it, which
    /// accepts every write. Credentials point at it while the guard lives.
    async fn mock_site() -> (wiremock::MockServer, EnvGuard, tempfile::TempDir) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": ADF}}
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
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/98765/blogposts",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": "777", "title": "Release notes",
                                                "status": "current", "spaceId": "98765"}]}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "888"})),
            )
            .mount(&server)
            .await;
        for method in ["PUT", "DELETE"] {
            wiremock::Mock::given(wiremock::matchers::method(method))
                .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
                .respond_with(wiremock::ResponseTemplate::new(200))
                .mount(&server)
                .await;
        }
        let guard = EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (server, guard, home)
    }

    /// The requests `server` received, as method and path with query, with
    /// any JSON body.
    async fn received(server: &wiremock::MockServer) -> Vec<(String, Option<serde_json::Value>)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                (
                    format!("{} {}{query}", r.method, r.url.path()),
                    r.body_json().ok(),
                )
            })
            .collect()
    }

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    fn create(document: Option<&str>) -> ConfluenceBlogCreateParams {
        ConfluenceBlogCreateParams {
            document: document.map(String::from),
            document_path: None,
            space_key: document.is_none().then(|| "ENG".to_string()),
            title: document.is_none().then(|| "Launch".to_string()),
            content: document.is_none().then(|| "# Hello".to_string()),
            content_path: None,
            format: None,
            unlink_media: false,
            dry_run: false,
        }
    }

    fn write(content: &str) -> ConfluenceBlogWriteParams {
        ConfluenceBlogWriteParams {
            expected_version: None,
            version_message: None,
            id: "777".to_string(),
            content: Some(content.to_string()),
            content_path: None,
            format: None,
            allow_mismatch: false,
            ignore_version: false,
            detach_comments: false,
            unlink_media: false,
            allow_unchanged: false,
            overwrite_editor_draft: false,
            dry_run: false,
            upload_images: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_reads_the_spaces_blog_posts() {
        let (server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_list(Parameters(ConfluenceBlogListParams {
                space: Some("ENG".to_string()),
                status: Some("trashed".to_string()),
                sort: Some("-created-date".to_string()),
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(text(&result).contains("Release notes"));
        let sent = received(&server).await;
        assert!(
            sent.iter().any(|(r, _)| r
                == "GET /wiki/api/v2/spaces/98765/blogposts?limit=25&status=trashed&sort=-created-date"),
            "{sent:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_without_a_space_reads_every_spaces_blog_posts() {
        let (server, _guard, _home) = mock_site().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": "777", "title": "Release notes",
                                                "status": "current", "spaceId": "98765"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let result = JiraiyaServer::new()
            .confluence_blog_list(Parameters(ConfluenceBlogListParams {
                space: None,
                status: None,
                sort: None,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(text(&result).contains("Release notes"));
        let sent = received(&server).await;
        // No space is resolved by key; the post's space is read for its key.
        assert!(!sent.iter().any(|(r, _)| r.contains("keys=")), "{sent:?}");
        assert!(
            sent.iter()
                .any(|(r, _)| r == "GET /wiki/api/v2/spaces?limit=1&ids=98765"),
            "{sent:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_write_dry_run_without_credentials_checks_only_the_input() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();
        let mut params = write("New body, [the desk](tel:+1555)");
        params.dry_run = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        // Issue #340: the warnings are a list in the preview's YAML.
        let (preview, warnings) = parse_with_warnings(&text);
        assert_eq!(warnings.len(), 2, "{text}");
        assert!(
            warnings[0].starts_with("the blog post was not read"),
            "{text}"
        );
        assert!(warnings[0].contains("only the input was checked"), "{text}");
        // Issue #204: the links are checked offline too.
        assert!(
            warnings[1].starts_with("Confluence will store the address of the link \"the desk\""),
            "{text}"
        );
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/api/v2/blogposts/777"),
            "{text}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_returns_a_blog_posts_document() {
        let (_server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_read(Parameters(ConfluenceBlogReadParams {
                id: "777".to_string(),
                format: None,
                version: None,
                rendered: None,
                section: SectionReadParams::default(),
            }))
            .await
            .unwrap();
        let document = text(&result);
        assert!(
            document.starts_with("---\ntype: confluence\ncontent_type: blogpost\n"),
            "{document}"
        );
        assert!(document.contains("Hello"), "{document}");
    }

    /// `confluence_blog_read_to_file` writes the blog post that
    /// `confluence_blog_read` would return and answers with the summary
    /// (#177).
    #[tokio::test(flavor = "current_thread")]
    async fn read_to_file_writes_the_blog_post_and_returns_a_summary() {
        let (_server, _guard, _home) = mock_site().await;
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("post.md");
        let read = || ConfluenceBlogReadParams {
            id: "777".to_string(),
            format: None,
            version: None,
            rendered: None,
            section: SectionReadParams::default(),
        };

        let result = JiraiyaServer::new()
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: read(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();
        let inline = JiraiyaServer::new()
            .confluence_blog_read(Parameters(read()))
            .await
            .unwrap();

        let summary = text(&result);
        assert!(summary.contains("format: jfm"), "{summary}");
        assert!(!summary.contains("Hello"), "{summary}");
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), text(&inline));
    }

    /// The file is checked before the blog post is fetched.
    #[tokio::test(flavor = "current_thread")]
    async fn read_to_file_refuses_an_existing_file() {
        let (_server, _guard, _home) = mock_site().await;
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("post.md");
        std::fs::write(&out_path, "keep me").unwrap();

        let error = JiraiyaServer::new()
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: ConfluenceBlogReadParams {
                    id: "777".to_string(),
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

        assert!(error.message.contains("Refusing to overwrite"), "{error:?}");
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "keep me");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_to_file_refuses_an_invalid_format() {
        let tmp = tempfile::tempdir().unwrap();
        let error = JiraiyaServer::new()
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: ConfluenceBlogReadParams {
                    id: "777".to_string(),
                    format: Some("xml".to_string()),
                    version: None,
                    rendered: None,
                    section: SectionReadParams::default(),
                },
                output_file: tmp.path().join("post.md").to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("Invalid format"), "{error:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_with_a_version_reads_that_version_of_the_blog_post() {
        let (server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_read(Parameters(ConfluenceBlogReadParams {
                id: "777".to_string(),
                format: Some("adf".to_string()),
                version: Some(1),
                rendered: None,
                section: SectionReadParams::default(),
            }))
            .await
            .unwrap();
        assert!(text(&result).contains("Hello"));
        let sent: Vec<String> = received(&server)
            .await
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        assert!(
            sent.contains(
                &"GET /wiki/api/v2/blogposts/777?body-format=atlas_doc_format&version=1"
                    .to_string()
            ),
            "{sent:?}"
        );
        assert!(!sent.iter().any(|r| r.contains("/pages/")), "{sent:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_posts_a_blog_post() {
        let (server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_create(Parameters(create(None)))
            .await
            .unwrap();
        assert_eq!(text(&result), "888");
        let sent = received(&server).await;
        let (request, body) = sent.iter().find(|(r, _)| r.starts_with("POST")).unwrap();
        assert_eq!(request, "POST /wiki/api/v2/blogposts");
        let body = body.as_ref().unwrap();
        assert_eq!(body["spaceId"], "98765");
        assert_eq!(body["title"], "Launch");
        assert_eq!(body["status"], "current");
        assert!(body.get("parentId").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_a_document_with_a_parent() {
        let (server, _guard, _home) = mock_site().await;
        let document = "---\ntype: confluence\ninstance: https://example.atlassian.net\ntitle: T\nspace_key: ENG\nparent_id: '5'\n---\n\nBody\n";
        let err = JiraiyaServer::new()
            .confluence_blog_create(Parameters(create(Some(document))))
            .await
            .unwrap_err();
        assert!(err.message.contains("no parent page"), "{err:?}");
        assert!(received(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_an_unknown_frontmatter_key_before_any_request() {
        // Issue #264: an unknown key was dropped. A dry run is refused too.
        let (server, _guard, _home) = mock_site().await;
        let document = "---\ntype: confluence\ncontent_type: blogpost\ntitle: Launch\nspace_key: ENG\nlabels: [news]\n---\n\nBody\n";
        for dry_run in [false, true] {
            let mut params = create(Some(document));
            params.dry_run = dry_run;
            let err = JiraiyaServer::new()
                .confluence_blog_create(Parameters(params))
                .await
                .unwrap_err();
            assert!(
                err.message
                    .contains("Unknown Confluence frontmatter key(s): labels."),
                "dry_run={dry_run}: {err:?}"
            );
        }
        assert!(received(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_frontmatter_in_content_before_any_request() {
        // Issue #277: `content` does not read frontmatter, so it is refused
        // rather than dropped.
        let (server, _guard, _home) = mock_site().await;
        let mut params = create(None);
        params.content = Some("---\ntype: confluence\ntitle: Other\n---\n\nBody\n".to_string());
        let err = JiraiyaServer::new()
            .confluence_blog_create(Parameters(params))
            .await
            .unwrap_err();
        assert!(
            err.message
                .contains("`content` opens with a JFM frontmatter block"),
            "{err:?}"
        );
        assert!(received(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_create_dry_run_previews_the_blogposts_request() {
        let (server, _guard, _home) = mock_site().await;
        let mut params = create(None);
        params.dry_run = true;
        let result = JiraiyaServer::new()
            .confluence_blog_create(Parameters(params))
            .await
            .unwrap();
        assert!(text(&result).contains("path: /wiki/api/v2/blogposts"));
        assert!(!received(&server)
            .await
            .iter()
            .any(|(r, _)| r.starts_with("POST")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_media_confluence_cannot_find_unless_asked() {
        // Issue rust-works/jiraiya#530.
        let (server, _guard, _home) = mock_site().await;
        let image = "![](){type=file id=UNKNOWN_MEDIA_ID collection=}";
        let params = |unlink_media: bool, dry_run: bool| ConfluenceBlogCreateParams {
            content: Some(image.to_string()),
            unlink_media,
            dry_run,
            ..create(None)
        };
        for dry_run in [false, true] {
            let err = JiraiyaServer::new()
                .confluence_blog_create(Parameters(params(false, dry_run)))
                .await
                .unwrap_err();
            assert!(
                err.message.starts_with(
                    "Refusing to create blog post \"Launch\": its body holds an image whose"
                ),
                "{err:?}"
            );
            assert!(
                err.message
                    .ends_with("To unlink it anyway, set `unlink_media: true`"),
                "{err:?}"
            );
        }
        assert!(received(&server).await.is_empty());

        let result = JiraiyaServer::new()
            .confluence_blog_create(Parameters(params(true, false)))
            .await
            .unwrap();
        assert_eq!(text(&result), "888");
        let sent = received(&server).await;
        let (request, body) = sent.iter().find(|(r, _)| r.starts_with("POST")).unwrap();
        assert_eq!(request, "POST /wiki/api/v2/blogposts");
        let adf: serde_json::Value =
            serde_json::from_str(body.as_ref().unwrap()["body"]["value"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            adf["content"][0]["content"][0]["attrs"]["id"],
            "UNKNOWN_MEDIA_ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_puts_to_the_blog_post() {
        let (server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write("New body")))
            .await
            .unwrap();
        assert!(text(&result).contains("Updated 777"));
        let sent = received(&server).await;
        let (request, body) = sent.iter().find(|(r, _)| r.starts_with("PUT")).unwrap();
        assert_eq!(request, "PUT /wiki/api/v2/blogposts/777");
        let body = body.as_ref().unwrap();
        assert_eq!(body["version"]["number"], 3);
        assert_eq!(body["title"], "Release notes");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_refuses_media_confluence_cannot_find_unless_asked() {
        // Issue rust-works/jiraiya#483.
        let (server, _guard, _home) = mock_site().await;
        let image = "![](){type=file id=UNKNOWN_MEDIA_ID collection=}";
        let err = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write(image)))
            .await
            .unwrap_err();
        assert!(
            err.message
                .starts_with("Refusing to write blog post 777: its body holds an image whose"),
            "{err:?}"
        );
        assert!(
            err.message
                .ends_with("To unlink it anyway, set `unlink_media: true`"),
            "{err:?}"
        );
        assert!(!received(&server)
            .await
            .iter()
            .any(|(r, _)| !r.starts_with("GET ")));

        let mut params = write(image);
        params.unlink_media = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        assert!(
            text.starts_with(
                "warning: an image whose attachment Confluence cannot find is stored as \
                 `UNKNOWN_ATTACHMENT`, unlinking it for good"
            ),
            "{text}"
        );
        let sent = received(&server).await;
        let (_, body) = sent.iter().find(|(r, _)| r.starts_with("PUT")).unwrap();
        let adf: serde_json::Value =
            serde_json::from_str(body.as_ref().unwrap()["body"]["value"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            adf["content"][0]["content"][0]["attrs"]["id"],
            "UNKNOWN_MEDIA_ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_refuses_unpublished_editor_changes_unless_asked() {
        // Issue rust-works/jiraiya#485.
        let (server, _guard, _home) = mock_site().await;
        crate::test_support::mount_editor_draft(
            &server,
            "blogposts",
            "777",
            "Release notes",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let err = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write("New body")))
            .await
            .unwrap_err();
        assert!(
            err.message
                .starts_with("Refusing to write blog post 777: its draft"),
            "{err:?}"
        );
        assert!(
            err.message
                .ends_with("To write it anyway, set `overwrite_editor_draft: true`"),
            "{err:?}"
        );
        assert!(crate::test_support::put_bodies(&server).await.is_empty());

        let mut params = write("New body");
        params.overwrite_editor_draft = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        assert!(
            text.starts_with("warning: the draft of blog post 777 in the Confluence editor"),
            "{text}"
        );
        assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writing_the_blog_posts_own_body_sends_nothing_unless_asked() {
        // Issue #487: the blog post already holds "Hello" under its title.
        let (server, _guard, _home) = mock_site().await;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write("Hello")))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "No changes detected: blog post 777 already has this title and body, so nothing \
             was written. To send it anyway, set `allow_unchanged: true`"
        );
        let puts = |sent: &[(String, Option<serde_json::Value>)]| {
            sent.iter().filter(|(r, _)| r.starts_with("PUT")).count()
        };
        assert_eq!(puts(&received(&server).await), 0);

        let mut params = write("Hello");
        params.allow_unchanged = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        assert!(text(&result).contains("Updated 777"));
        assert_eq!(puts(&received(&server).await), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_refuses_to_detach_an_open_comment_unless_asked() {
        // Issue #194.
        let (server, _guard, _home) = mock_site().await;
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hello",
                "marks": [{"type": "annotation",
                    "attrs": {"id": "a", "annotationType": "inlineComment"}}]}]}]});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "101", "resolutionStatus": "open",
                        "properties": {"inlineMarkerRef": "a"}}]
                })),
            )
            .mount(&server)
            .await;

        let err = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write("New body")))
            .await
            .unwrap_err();
        assert!(
            err.message.contains(
                "Refusing to write blog post 777: the new body drops the highlight of 1 open \
                 inline comment (comment 101 on \"Hello\")"
            ),
            "{err:?}"
        );
        assert!(err.message.contains("`detach_comments: true`"), "{err:?}");
        let puts = |sent: &[(String, Option<serde_json::Value>)]| {
            sent.iter().filter(|(r, _)| r.starts_with("PUT")).count()
        };
        assert_eq!(puts(&received(&server).await), 0);

        let mut params = write("New body");
        params.detach_comments = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        assert!(
            text.starts_with("warning: detaching 1 open inline comment"),
            "{text}"
        );
        assert!(text.contains("Updated 777"), "{text}");
        assert_eq!(puts(&received(&server).await), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_keeps_a_highlight_added_since_the_read() {
        let (server, _guard, _home) = mock_site().await;
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hello",
                "marks": [{"type": "annotation",
                    "attrs": {"id": "a", "annotationType": "inlineComment"}}]}]}]});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        for dry_run in [true, false] {
            let mut params = write(
                "---\ntype: confluence\ncontent_type: blogpost\npage_id: '777'\n\
                 title: Renamed\ncomment_markers: []\n---\n\nHello\n",
            );
            params.dry_run = dry_run;
            let result = JiraiyaServer::new()
                .confluence_blog_write(Parameters(params))
                .await
                .unwrap();
            let text = text(&result);
            assert!(
                text.contains("keeping 1 inline-comment highlight"),
                "{text}"
            );
        }
        let puts = crate::test_support::put_bodies(&server).await;
        assert_eq!(puts.len(), 1);
        assert!(puts[0].to_string().contains("annotation"), "{}", puts[0]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_refuses_a_pages_document_and_previews_a_dry_run() {
        let (server, _guard, _home) = mock_site().await;
        let page = "---\ntype: confluence\ninstance: https://example.atlassian.net\npage_id: '777'\ntitle: T\nspace_key: ENG\n---\n\nBody\n";
        let err = JiraiyaServer::new()
            .confluence_blog_write(Parameters(write(page)))
            .await
            .unwrap_err();
        assert!(err.message.contains("it is a page's document"), "{err:?}");
        assert!(err.message.contains("allow_mismatch"), "{err:?}");

        let mut params = write("New body");
        params.dry_run = true;
        let result = JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        assert!(text(&result).contains("path: /wiki/api/v2/blogposts/777"));
        assert!(!received(&server)
            .await
            .iter()
            .any(|(r, _)| r.starts_with("PUT")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_needs_confirm_and_then_deletes_the_blog_post() {
        let (server, _guard, _home) = mock_site().await;
        let server_api = JiraiyaServer::new();
        let err = server_api
            .confluence_blog_delete(Parameters(ConfluenceBlogDeleteParams {
                id: "777".to_string(),
                confirm: false,
                purge: None,
                draft: None,
                dry_run: false,
            }))
            .await
            .unwrap_err();
        assert!(
            err.message
                .contains("confluence_blog_delete deletes a blog post"),
            "{err:?}"
        );
        assert!(received(&server).await.is_empty());

        let result = server_api
            .confluence_blog_delete(Parameters(ConfluenceBlogDeleteParams {
                id: "777".to_string(),
                confirm: true,
                purge: Some(true),
                draft: None,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "Moved blog post 777 to the trash, then purged it (deleted permanently)"
        );
        let sent: Vec<String> = received(&server)
            .await
            .into_iter()
            .map(|s| s.0)
            .filter(|s| !s.starts_with("GET "))
            .collect();
        // A current blog post is moved to the trash, then purged.
        assert_eq!(
            sent,
            [
                "DELETE /wiki/api/v2/blogposts/777",
                "DELETE /wiki/api/v2/blogposts/777?purge=true"
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_discards_a_draft_blog_post_only_with_draft() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "777", "title": "Launch", "status": "draft"}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("draft", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let tools = JiraiyaServer::new();
        let params = |confirm, purge, draft| ConfluenceBlogDeleteParams {
            id: "777".to_string(),
            confirm,
            purge,
            draft,
            dry_run: false,
        };

        // Nothing is sent without `confirm`, with `purge`, or without `draft`.
        let err = tools
            .confluence_blog_delete(Parameters(params(false, None, Some(true))))
            .await
            .unwrap_err();
        assert!(err.message.contains("pass `confirm: true`"), "{err:?}");
        let err = tools
            .confluence_blog_delete(Parameters(params(true, Some(true), Some(true))))
            .await
            .unwrap_err();
        assert!(err.message.contains("cannot be combined"), "{err:?}");
        let err = tools
            .confluence_blog_delete(Parameters(params(true, None, None)))
            .await
            .unwrap_err();
        assert!(
            err.message.contains(
                "Blog post 777 is a draft that has never been published, so it was not deleted: \
                 discard it with `--draft` (`draft: true` over MCP)"
            ),
            "{err:?}"
        );
        assert!(!received(&server)
            .await
            .iter()
            .any(|(r, _)| r.starts_with("DELETE")));

        let result = tools
            .confluence_blog_delete(Parameters(params(true, None, Some(true))))
            .await
            .unwrap();
        assert_eq!(text(&result), "Discarded draft blog post 777");
        let sent: Vec<String> = received(&server)
            .await
            .into_iter()
            .map(|s| s.0)
            .filter(|s| !s.starts_with("GET "))
            .collect();
        assert_eq!(sent, ["DELETE /wiki/api/v2/blogposts/777?draft=true"]);
    }

    /// Mounts, ahead of [`mock_site`]'s mocks, a site in UTC whose blog posts
    /// holding the title looked up are `holders`, and blog post 777 published
    /// on 2026-11-30.
    async fn mount_dated_holders(server: &wiremock::MockServer, holders: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/settings/systemInfo",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"defaultTimeZone": "UTC"})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/spaces/98765/blogposts",
            ))
            .and(wiremock::matchers::query_param("limit", "250"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": holders })),
            )
            .with_priority(1)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": ADF}},
                    "_links": {"webui": "/spaces/ENG/blog/2026/11/30/777/Release+notes"}
                })),
            )
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// Whether `server` received a write.
    async fn wrote(server: &wiremock::MockServer) -> bool {
        received(server)
            .await
            .iter()
            .any(|(r, _)| !r.starts_with("GET"))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_refuses_a_title_held_the_same_day_even_in_a_dry_run() {
        let _now = crate::atlassian::blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap());
        let (server, _guard, _home) = mock_site().await;
        mount_dated_holders(
            &server,
            serde_json::json!([crate::test_support::dated_blog_post(
                "555",
                "LAUNCH",
                "2026/11/30"
            )]),
        )
        .await;
        for dry_run in [true, false] {
            let mut params = create(None);
            params.dry_run = dry_run;
            let err = JiraiyaServer::new()
                .confluence_blog_create(Parameters(params))
                .await
                .unwrap_err();
            assert!(
                err.message.contains(
                    "The title \"Launch\" is taken in space ENG on 2026-11-30: blog post 555"
                ),
                "{err:?}"
            );
        }
        assert!(!wrote(&server).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_create_dry_run_warns_when_it_cannot_check_the_title() {
        // The mock site does not serve its time zone.
        let (server, _guard, _home) = mock_site().await;
        let mut params = create(None);
        params.dry_run = true;
        let result = JiraiyaServer::new()
            .confluence_blog_create(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        // Issue #340: the warning is a list in the preview's YAML.
        let (preview, warnings) = parse_with_warnings(&text);
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0].starts_with(
                "the title was not checked against the blog posts of space ENG: the site's time \
                 zone could not be read"
            ),
            "{text}"
        );
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/api/v2/blogposts"),
            "{text}"
        );
        assert!(!wrote(&server).await);
    }

    /// Issue rust-works/jiraiya#612: a real create says so too, in the
    /// warnings the server adds to the call's result.
    #[tokio::test(flavor = "current_thread")]
    async fn a_create_warns_when_it_cannot_check_the_title() {
        // The mock site does not serve its time zone.
        let (server, _guard, _home) = mock_site().await;
        let (result, warnings) = crate::atlassian::warnings::collect(
            JiraiyaServer::new().confluence_blog_create(Parameters(create(None))),
        )
        .await;
        assert_eq!(text(&result.unwrap()), "888");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "the title was not checked against the blog posts of space ENG: the site's time \
                 zone could not be read"
            ),
            "{warnings:?}"
        );
        assert!(wrote(&server).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn write_refuses_a_rename_to_a_title_held_on_the_posts_date() {
        let (server, _guard, _home) = mock_site().await;
        mount_dated_holders(
            &server,
            serde_json::json!([
                crate::test_support::dated_blog_post("554", "Other", "2026/11/29"),
                crate::test_support::dated_blog_post("555", "other", "2026/11/30"),
            ]),
        )
        .await;
        let document = format!(
            "---\ntype: confluence\ncontent_type: blogpost\ninstance: {}\npage_id: '777'\n\
             title: Other\nspace_key: ENG\n---\n\nBody\n",
            server.uri()
        );
        for dry_run in [true, false] {
            let mut params = write(&document);
            params.dry_run = dry_run;
            let err = JiraiyaServer::new()
                .confluence_blog_write(Parameters(params))
                .await
                .unwrap_err();
            assert!(
                err.message.contains(
                    "The title \"Other\" is taken in space ENG on 2026-11-30: blog post 555"
                ),
                "{err:?}"
            );
        }
        assert!(!wrote(&server).await);
    }

    // ── confluence_blog_publish, confluence_blog_restore (rust-works/jiraiya#250) ──

    /// A site whose blog post 777, titled Launch, is `status` at `version`
    /// with the web link of a post of `date` (none for a draft), in space
    /// ENG (ID 98765). The site is in UTC when `zone`, and no other blog post
    /// holds the title. Credentials point at it while the guard lives.
    async fn lifecycle_site(
        status: &str,
        version: u32,
        date: Option<&str>,
        zone: bool,
    ) -> (wiremock::MockServer, EnvGuard, tempfile::TempDir) {
        let server = wiremock::MockServer::start().await;
        let webui = date.map_or_else(
            || "/pages/resumedraft.action?draftId=777".to_string(),
            |date| format!("/spaces/ENG/blog/{date}/777/launch"),
        );
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("version", "1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Kickoff", "status": "historical",
                    "spaceId": "98765", "version": {"number": 1}
                })),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777", "title": "Launch", "status": status,
                    "spaceId": "98765", "version": {"number": version},
                    "body": {"atlas_doc_format": {"value": ADF}},
                    "_links": {"webui": webui}
                })),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_space_title_holders(&server, "98765", serde_json::json!([]))
            .await;
        if zone {
            crate::test_support::mount_blog_title_lookup(&server, "98765", serde_json::json!([]))
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/777/version",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"number": 4})),
            )
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (server, guard, home)
    }

    /// The requests `server` received that change something.
    async fn changes(server: &wiremock::MockServer) -> Vec<(String, Option<serde_json::Value>)> {
        received(server)
            .await
            .into_iter()
            .filter(|(request, _)| !request.starts_with("GET "))
            .collect()
    }

    fn restore(version: Option<u32>, dry_run: bool) -> ConfluenceBlogRestoreParams {
        ConfluenceBlogRestoreParams {
            id: "777".to_string(),
            version,
            message: None,
            restore_title: false,
            detach_comments: false,
            overwrite_editor_draft: false,
            dry_run,
        }
    }

    #[tokio::test]
    async fn publish_puts_the_draft_blog_post_as_version_1() {
        let _now = crate::atlassian::blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap());
        let (server, _guard, _home) = lifecycle_site("draft", 1, None, true).await;
        let result = JiraiyaServer::new()
            .confluence_blog_publish(Parameters(ConfluenceBlogPublishParams {
                id: "777".to_string(),
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "Published blog post 777 (Launch) as version 1."
        );
        let sent = changes(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "PUT /wiki/api/v2/blogposts/777");
        let body = sent[0].1.as_ref().unwrap();
        assert_eq!(body["status"], "current");
        assert_eq!(body["version"]["number"], 1);
        assert!(received(&server).await.iter().any(|(request, _)| request
            == "GET /wiki/api/v2/spaces/98765/blogposts?title=Launch&status=current&limit=250"));
    }

    #[tokio::test]
    async fn a_publish_dry_run_warns_of_a_title_it_could_not_check() {
        let (server, _guard, _home) = lifecycle_site("draft", 1, None, false).await;
        let result = JiraiyaServer::new()
            .confluence_blog_publish(Parameters(ConfluenceBlogPublishParams {
                id: "777".to_string(),
                dry_run: true,
            }))
            .await
            .unwrap();
        let text = text(&result);
        // Issue #340: the warning is a list in the preview's YAML.
        let (preview, warnings) = parse_with_warnings(&text);
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0].starts_with(
                "the title was not checked against the blog posts of space ENG: the site's time \
                 zone could not be read"
            ),
            "{text}"
        );
        assert_eq!(preview["dry_run"].as_bool(), Some(true), "{text}");
        assert_eq!(preview["method"].as_str(), Some("PUT"), "{text}");
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/api/v2/blogposts/777"),
            "{text}"
        );
        assert_eq!(
            preview["body"]["status"].as_str(),
            Some("current"),
            "{text}"
        );
        assert!(changes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn publish_refuses_a_published_blog_post() {
        let (server, _guard, _home) = lifecycle_site("current", 2, Some("2026/11/29"), true).await;
        let err = JiraiyaServer::new()
            .confluence_blog_publish(Parameters(ConfluenceBlogPublishParams {
                id: "777".to_string(),
                dry_run: false,
            }))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("Blog post 777 is already published"),
            "{err:?}"
        );
        assert!(changes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn restore_puts_a_trashed_blog_post_back() {
        let (server, _guard, _home) = lifecycle_site("trashed", 2, Some("2026/11/29"), true).await;
        let result = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(restore(None, false)))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "Restored blog post 777 (Launch) from the trash."
        );
        let sent = changes(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "PUT /wiki/api/v2/blogposts/777");
        assert_eq!(sent[0].1.as_ref().unwrap()["version"]["number"], 3);
    }

    #[tokio::test]
    async fn a_restore_dry_run_warns_of_a_blog_post_without_a_date() {
        let (server, _guard, _home) = lifecycle_site("trashed", 2, None, true).await;
        let result = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(restore(None, true)))
            .await
            .unwrap();
        let text = text(&result);
        // Issue #340: the warning is a list in the preview's YAML.
        let (preview, warnings) = parse_with_warnings(&text);
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0].starts_with(
                "the title was not checked against the blog posts of space ENG: the blog post's \
                 web link carries no date"
            ),
            "{text}"
        );
        assert_eq!(preview["method"].as_str(), Some("PUT"), "{text}");
        // A blog post has no parent to speak of.
        assert!(!text.contains("outcome:"), "{text}");
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/api/v2/blogposts/777"),
            "{text}"
        );
        assert_eq!(
            preview["body"]["version"]["number"].as_u64(),
            Some(3),
            "{text}"
        );
        assert!(changes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_version_restore_dry_run_lists_a_title_it_could_not_check_in_its_yaml() {
        let (server, _guard, _home) = lifecycle_site("current", 3, None, true).await;
        let mut params = restore(Some(1), true);
        params.restore_title = true;
        let result = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(params))
            .await
            .unwrap();
        let text = text(&result);
        // Issue #340: the warning joins the preview's YAML document, beside
        // the title the restore brings back.
        let (preview, warnings) = parse_with_warnings(&text);
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(
            warnings[0]
                .starts_with("the title was not checked against the blog posts of space ENG"),
            "{text}"
        );
        assert_eq!(preview["method"].as_str(), Some("POST"), "{text}");
        assert_eq!(
            preview["path"].as_str(),
            Some("/wiki/rest/api/content/777/version"),
            "{text}"
        );
        assert_eq!(
            preview["body"]["params"]["versionNumber"].as_u64(),
            Some(1),
            "{text}"
        );
        assert_eq!(
            preview["restored_title"].as_str(),
            Some("Kickoff"),
            "{text}"
        );
        assert!(changes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_version_restore_over_unpublished_editor_changes_needs_overwrite_editor_draft() {
        // Issue rust-works/jiraiya#485.
        let (server, _guard, _home) = lifecycle_site("current", 3, Some("2026/11/29"), true).await;
        crate::test_support::mount_editor_draft(
            &server,
            "blogposts",
            "777",
            "Launch",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let err = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(restore(Some(1), false)))
            .await
            .unwrap_err();
        assert!(
            err.message
                .starts_with("Refusing to restore version 1 of blog post 777: its draft"),
            "{err:?}"
        );
        assert!(changes(&server).await.is_empty());

        let mut params = restore(Some(1), false);
        params.overwrite_editor_draft = true;
        let result = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(params))
            .await
            .unwrap();
        assert!(
            text(&result).starts_with("warning: the draft of blog post 777"),
            "{}",
            text(&result)
        );
        assert_eq!(changes(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn restore_with_a_version_restores_it_on_the_server() {
        let (server, _guard, _home) = lifecycle_site("current", 3, Some("2026/11/29"), true).await;
        let mut params = restore(Some(1), true);
        params.restore_title = true;
        let preview = text(
            &JiraiyaServer::new()
                .confluence_blog_restore(Parameters(params))
                .await
                .unwrap(),
        );
        assert!(
            preview.contains("path: /wiki/rest/api/content/777/version"),
            "{preview}"
        );
        assert!(preview.ends_with("restored_title: Kickoff\n"), "{preview}");
        assert!(changes(&server).await.is_empty());

        let mut params = restore(Some(1), false);
        params.message = Some("back".to_string());
        let result = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(params))
            .await
            .unwrap();
        assert_eq!(
            text(&result),
            "Restored version 1 of blog post 777 as version 4."
        );
        assert_eq!(
            changes(&server).await,
            [(
                "POST /wiki/rest/api/content/777/version".to_string(),
                Some(serde_json::json!({
                    "operationKey": "restore",
                    "params": {"versionNumber": 1, "message": "back", "restoreTitle": false}
                }))
            )]
        );
    }

    #[tokio::test]
    async fn restore_refuses_version_options_without_a_version() {
        let (server, _guard, _home) = lifecycle_site("trashed", 2, Some("2026/11/29"), true).await;
        let mut params = restore(None, false);
        params.restore_title = true;
        let err = JiraiyaServer::new()
            .confluence_blog_restore(Parameters(params))
            .await
            .unwrap_err();
        assert!(
            err.message
                .contains("without one, the blog post is restored from the trash"),
            "{err:?}"
        );
        assert!(received(&server).await.is_empty());
    }

    /// `confluence_blog_read` and `confluence_blog_read_to_file` with
    /// `rendered` read the blog post's export view (issue #448).
    #[tokio::test(flavor = "current_thread")]
    async fn confluence_blog_read_rendered_returns_the_macro_output() {
        use crate::test_support::{assert_rendered_macros, mount_rendered, RENDERED_MACRO_HTML};
        let server = wiremock::MockServer::start().await;
        mount_rendered(
            &server,
            ConfluenceContentType::BlogPost,
            None,
            RENDERED_MACRO_HTML,
        )
        .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.md");
        let params = || -> ConfluenceBlogReadParams {
            serde_json::from_value(serde_json::json!({"id": "12345", "rendered": true})).unwrap()
        };
        let tools = JiraiyaServer::new();

        let inline = tools
            .confluence_blog_read(Parameters(params()))
            .await
            .unwrap();
        tools
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: params(),
                output_file: out.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();

        let text = &inline.content[0].as_text().unwrap().text;
        assert!(text.contains("content_type: blogpost\n"), "{text}");
        assert_rendered_macros(&std::fs::read_to_string(&out).unwrap());

        let with_format = || -> ConfluenceBlogReadParams {
            serde_json::from_value(
                serde_json::json!({"id": "12345", "rendered": true, "format": "adf"}),
            )
            .unwrap()
        };
        assert!(tools
            .confluence_blog_read(Parameters(with_format()))
            .await
            .is_err());
        assert!(tools
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: with_format(),
                output_file: out.to_str().unwrap().to_string(),
                overwrite: Some(true),
            }))
            .await
            .is_err());
    }

    // ── max_response_bytes (rust-works/jiraiya#568) ──

    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

    const CUT: &str = "\n\n[output truncated]";

    #[tokio::test]
    async fn reads_are_capped_but_not_the_document_to_write_back() {
        let (_server, _guard, home) = mock_site().await;
        let _cap = cap_responses_at(4);
        let tools = JiraiyaServer::new();
        let read = || ConfluenceBlogReadParams {
            id: "777".to_string(),
            format: None,
            version: None,
            rendered: None,
            section: SectionReadParams::default(),
        };

        let listed = tools
            .confluence_blog_list(Parameters(ConfluenceBlogListParams {
                space: Some("ENG".to_string()),
                status: None,
                sort: None,
                cursor: None,
                limit: None,
            }))
            .await
            .unwrap();
        assert!(cut_answer(&listed).ends_with(CUT));

        let summary = tools
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: read(),
                output_file: home.path().join("post.md").to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();
        assert!(cut_answer(&summary).ends_with(CUT));

        let source = tools
            .confluence_blog_read(Parameters(read()))
            .await
            .unwrap();
        assert_eq!(source.content.len(), 1);
        assert!(text(&source).contains("Hello"));
    }

    #[tokio::test]
    async fn a_change_under_a_small_cap_keeps_what_it_did() {
        let (_server, _guard, _home) = mock_site().await;
        let _cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();

        let created = tools
            .confluence_blog_create(Parameters(create(None)))
            .await
            .unwrap();
        assert_eq!(texts(&created), ["888"]);

        // The warning in front of the record is what is cut.
        let linked = "[desk](https://example.com \"the desk\")";
        let written = tools
            .confluence_blog_write(Parameters(write(linked)))
            .await
            .unwrap();
        assert_eq!(cut_answer(&written), format!("{CUT}\nUpdated 777"));

        let mut preview = write(linked);
        preview.dry_run = true;
        let previewed = tools
            .confluence_blog_write(Parameters(preview))
            .await
            .unwrap();
        assert!(cut_answer(&previewed).ends_with(CUT));

        let deleted = tools
            .confluence_blog_delete(Parameters(ConfluenceBlogDeleteParams {
                id: "777".to_string(),
                confirm: true,
                purge: None,
                draft: None,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_eq!(texts(&deleted), ["Moved blog post 777 to the trash"]);
    }

    #[tokio::test]
    async fn a_publish_under_a_small_cap_keeps_what_it_did() {
        let (_server, _guard, _home) = lifecycle_site("draft", 1, None, false).await;
        let _cap = cap_responses_at(1);
        let published = JiraiyaServer::new()
            .confluence_blog_publish(Parameters(ConfluenceBlogPublishParams {
                id: "777".to_string(),
                dry_run: false,
            }))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&published),
            format!("{CUT}\nPublished blog post 777 (Launch) as version 1.")
        );
    }

    #[tokio::test]
    async fn a_restore_under_a_small_cap_keeps_what_it_did() {
        let (_server, _guard, _home) = lifecycle_site("trashed", 2, None, true).await;
        let _cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();

        let previewed = tools
            .confluence_blog_restore(Parameters(restore(None, true)))
            .await
            .unwrap();
        assert!(cut_answer(&previewed).ends_with(CUT));

        let restored = tools
            .confluence_blog_restore(Parameters(restore(None, false)))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&restored),
            format!("{CUT}\nRestored blog post 777 (Launch) from the trash.")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blog_write_stores_the_version_message() {
        // Issue rust-works/jiraiya#509.
        let (server, _guard, _home) = mock_site().await;
        let mut params = write("New body");
        params.version_message = Some("Why".to_string());
        params.detach_comments = true;
        JiraiyaServer::new()
            .confluence_blog_write(Parameters(params))
            .await
            .unwrap();
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent[0]["version"]["message"], "Why");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confluence_blog_read_storage_returns_raw_xhtml() {
        use serde_json::json;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let storage_xml = "<p>Blog post storage</p>";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .and(query_param("body-format", "storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "777",
                "title": "Release notes",
                "status": "current",
                "spaceId": "98765",
                "version": {"number": 1},
                "body": {"storage": {"representation": "storage", "value": storage_xml}}
            })))
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        let params = || -> ConfluenceBlogReadParams {
            serde_json::from_value(json!({"id": "777", "format": "storage"})).unwrap()
        };
        let out_path = home.path().join("blog.xml");

        let inline = JiraiyaServer::new()
            .confluence_blog_read(Parameters(params()))
            .await
            .unwrap();
        let summary = JiraiyaServer::new()
            .confluence_blog_read_to_file(Parameters(ConfluenceBlogReadToFileParams {
                read: params(),
                output_file: out_path.to_str().unwrap().to_string(),
                overwrite: None,
            }))
            .await
            .unwrap();

        assert_eq!(inline.content[0].as_text().unwrap().text, storage_xml);
        assert!(summary.content[0]
            .as_text()
            .unwrap()
            .text
            .contains("format: storage"));
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), storage_xml);
    }
}
