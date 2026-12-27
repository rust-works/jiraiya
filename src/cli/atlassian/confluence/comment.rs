//! CLI commands for comments on Confluence pages and blog posts.

use std::io::{self, BufRead, Write};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::api::AtlassianApi;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::comment_body::{check_comment_body, render_comment_body_jfm};
use crate::atlassian::confluence_api::{
    check_comment_body_storage, ConfluenceApi, OnReplies, BLOG_FLAG_CLI,
};
use crate::atlassian::confluence_links::{check_body, LinkWrite};
use crate::atlassian::confluence_media::{
    check_comment_unknown_media, CommentWrite, OnUnknownMedia,
};
use crate::atlassian::confluence_types::{
    CommentKind, CommentReply, ConfluenceComment, ConfluenceContentType, InlineAnchor,
};
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::inline_comment::{
    audit_inline_comments, reanchor_inline_comment, CommentDrift, DriftStatus, ReanchorOutcome,
};
use crate::atlassian::media_embed::{has_embeddable_images, ConfluenceAttachmentStore};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::section_view::refuse_view;
use crate::atlassian::warnings;
use crate::cli::atlassian::confluence::storage;
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, ConfluenceWriteFormat, ContentFormat, Listing,
    OutputFormat, StorageFormat, Table,
};
use crate::cli::atlassian::helpers::{
    create_client, embed_input_images, input_name, print_new_warnings, print_write_warnings,
    read_input, UPLOAD_IMAGES_HELP,
};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_eprintln, safe_println, safe_writeln};

/// Manages comments on a Confluence page.
#[derive(Parser)]
pub struct CommentCommand {
    /// The comment subcommand to execute.
    #[command(subcommand)]
    pub command: CommentSubcommands,
}

/// Comment subcommands.
#[derive(Subcommand)]
pub enum CommentSubcommands {
    /// Prints a page's comments from the local store as JSON, placed against a file.
    ///
    /// Reads only what `confluence sync` stored: no request is sent and no
    /// credentials are needed, so it works offline. PAGE is a JFM file of the
    /// page (`-` reads one from standard input, as an editor does with an
    /// unsaved buffer), a page ID or a page's URL. With a file, each inline
    /// comment is placed in it: `on_this_text`, `text_changed`,
    /// `not_in_this_version` or `uncertain`; a footer comment is on the
    /// `whole_page`. With an ID or URL the site is the configured one (or
    /// `--instance`) and nothing is placed.
    ///
    /// The JSON is described in the user guide, and its `format` changes when
    /// it changes incompatibly.
    Stored(crate::cli::atlassian::confluence::stored::StoredCommand),
    /// Queues comment changes offline, to send later with `confluence sync --send`.
    ///
    /// Nothing here sends a request. Changes to a stored comment are checked
    /// against the local store, so run `confluence sync` first. The queue is
    /// kept in the private store, and each change is sent only by the account
    /// that queued it.
    Queue(crate::cli::atlassian::confluence::queue::QueueCommand),
    /// Lists comments on a Confluence page or blog post (mirrors the `confluence_comment_list` MCP tool).
    ///
    /// Comment authors are returned as Atlassian account IDs — resolve them to
    /// display names with `jiraiya confluence user get`.
    List(ListCommand),
    /// Adds a footer comment to a Confluence page or blog post (mirrors the `confluence_comment_add` MCP tool).
    ///
    /// Prints the new comment's ID, which `comment reply`, `comment edit` and
    /// `comment delete` take.
    Add(AddCommand),
    /// Adds an inline (anchored) comment to a Confluence page or blog post (mirrors the `confluence_comment_add_inline` MCP tool).
    ///
    /// Prints the new comment's ID, which `comment reply`, `comment edit`,
    /// `comment delete`, `comment resolve` and `comment reopen` take.
    AddInline(AddInlineCommand),
    /// Lists the replies of a comment (mirrors the `confluence_comment_replies` MCP tool).
    ///
    /// A footer reply to a reply nests under it, so the replies of a footer
    /// comment are listed at every depth, each followed by its own replies and
    /// naming the comment it answers. An inline reply always joins the thread's
    /// first comment, so an inline thread has one level.
    Replies(RepliesCommand),
    /// Replies to a footer or inline comment (mirrors the `confluence_comment_reply` MCP tool).
    ///
    /// Prints the new comment's ID, which `comment edit` and `comment delete`
    /// take. A footer reply to a reply nests under it, while an inline reply to a
    /// reply joins the thread's first comment. A reply to a resolved inline thread
    /// leaves it resolved.
    Reply(ReplyCommand),
    /// Audits inline comments for anchor drift (mirrors the `confluence_comment_audit` MCP tool).
    ///
    /// Inline-comment anchors do NOT follow text edits: when the annotated text is
    /// rewritten, Confluence keeps the mark on whatever original characters survive.
    /// This compares each comment's currently-anchored text against the reviewer's
    /// original highlight and reports the drift. A comment with no marker, such as
    /// a reply left behind when the first comment of its thread is deleted, is
    /// reported as `UNANCHORED`, with the highlight Confluence stores on it, if
    /// any. Read-only.
    Audit(AuditCommand),
    /// Moves an inline comment's anchor to a new text run (mirrors the `confluence_comment_reanchor` MCP tool).
    ///
    /// Operates entirely on ADF (it never round-trips through JFM, which would
    /// discard the annotation marks the anchor depends on). Destructive — the page
    /// or blog post is updated — so it prompts for confirmation unless `--force`.
    /// A comment that `audit` reports as `UNANCHORED` has no marker to move, and
    /// is refused.
    ///
    /// A published page or blog post whose draft in the Confluence editor differs
    /// from it, and may hold unpublished changes, is not updated (dry run
    /// included) unless `--overwrite-editor-draft` is given; `--force` does not
    /// skip this check.
    Reanchor(ReanchorCommand),
    /// Edits an existing comment's body (mirrors the `confluence_comment_edit` MCP tool).
    Edit(EditCommand),
    /// Deletes a comment (mirrors the `confluence_comment_delete` MCP tool).
    Delete(DeleteCommand),
    /// Resolves an inline comment (mirrors the `confluence_comment_resolve` MCP tool).
    Resolve(ResolveCommand),
    /// Reopens a resolved inline comment (mirrors the `confluence_comment_reopen` MCP tool).
    Reopen(ReopenCommand),
}

impl CommentCommand {
    /// Executes the comment command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            CommentSubcommands::Stored(cmd) => cmd.execute(),
            CommentSubcommands::Queue(cmd) => cmd.execute(),
            CommentSubcommands::List(cmd) => cmd.execute().await,
            CommentSubcommands::Add(cmd) => cmd.execute().await,
            CommentSubcommands::AddInline(cmd) => cmd.execute().await,
            CommentSubcommands::Replies(cmd) => cmd.execute().await,
            CommentSubcommands::Reply(cmd) => cmd.execute().await,
            CommentSubcommands::Audit(cmd) => cmd.execute().await,
            CommentSubcommands::Reanchor(cmd) => cmd.execute().await,
            CommentSubcommands::Edit(cmd) => cmd.execute().await,
            CommentSubcommands::Delete(cmd) => cmd.execute().await,
            CommentSubcommands::Resolve(cmd) => cmd.execute().await,
            CommentSubcommands::Reopen(cmd) => cmd.execute().await,
        }
    }
}

/// `--kind` filter for `confluence comment list`.
///
/// `All` (the default) issues both the footer and inline list calls and
/// concatenates the results so a single invocation surfaces every comment on
/// the page.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CommentKindFilter {
    /// Page-level footer comments only.
    Footer,
    /// Inline (anchored) comments only.
    Inline,
    /// Both kinds, concatenated and sorted by creation time.
    All,
}

/// `--kind` selector for `confluence comment replies` (no `All` — replies live
/// on a kind-specific endpoint, so the caller must commit to one).
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CommentKindArg {
    /// Replies under a footer comment.
    Footer,
    /// Replies under an inline comment.
    Inline,
}

impl From<CommentKindArg> for CommentKind {
    fn from(k: CommentKindArg) -> Self {
        match k {
            CommentKindArg::Footer => Self::Footer,
            CommentKindArg::Inline => Self::Inline,
        }
    }
}

/// Lists comments on a Confluence page or blog post.
#[derive(Parser)]
pub struct ListCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// Which kind of comments to show.
    #[arg(long, value_enum, default_value_t = CommentKindFilter::All)]
    pub kind: CommentKindFilter,

    /// Maximum number of comments to display, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: usize,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,

    /// Reads the bodies as storage format, as they are (`body_storage` in JSON
    /// and YAML), from Confluence Server or Data Center, replies included.
    /// Needed there; Cloud comments are not listed this way.
    #[arg(long, value_enum)]
    pub format: Option<StorageFormat>,
}

impl ListCommand {
    /// Fetches and displays comments.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        if self.format.is_some() {
            return storage::run_list_comments(
                &api,
                ConfluenceContentType::from_blog_flag(self.blog),
                &self.id,
                self.kind,
                self.limit,
                &self.output,
            )
            .await;
        }
        run_list_comments(
            &api,
            ConfluenceContentType::from_blog_flag(self.blog),
            &self.id,
            self.kind,
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Adds a footer comment to a Confluence page or blog post.
#[derive(Parser)]
pub struct AddCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body of a
    /// comment on Confluence Server or Data Center.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a comment is
    /// refused.
    #[arg(long)]
    pub unlink_media: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl AddCommand {
    /// Reads input, embeds its images, converts it to ADF, and posts the
    /// comment.
    pub async fn execute(self) -> Result<()> {
        let content_type = ConfluenceContentType::from_blog_flag(self.blog);
        let Some(format) = self.format.converted() else {
            let body = read_storage_comment(
                self.file.as_deref(),
                &[
                    (self.unlink_media, "--unlink-media"),
                    (self.upload_images, "--upload-images"),
                ],
            )?;
            let api = ConfluenceApi::new(create_client()?.0);
            return storage::run_add_comment(&api, content_type, &self.id, &body).await;
        };
        let (adf, api) = read_comment_with_images(
            CommentInput {
                file: self.file.as_deref(),
                format,
                write: CommentWrite::Add(content_type, &self.id),
                unlink_media: self.unlink_media,
            },
            Some(&self.id),
            self.upload_images,
            CommentTarget::Footer(content_type, &self.id),
        )
        .await?;
        let api = api_or_new(api)?;
        run_add_comment(&api, content_type, &self.id, &adf, &mut io::stdout()).await
    }
}

/// Adds an inline (anchored) comment to a Confluence page or blog post.
#[derive(Parser)]
pub struct AddInlineCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format.
    #[arg(long, value_enum, default_value_t = ContentFormat::Jfm)]
    pub format: ContentFormat,

    /// Exact text on the page or blog post that the comment should anchor to.
    #[arg(long)]
    pub anchor_text: String,

    /// 1-based occurrence to anchor to when `--anchor-text` appears more than
    /// once on the page or blog post, not counting code blocks, which cannot hold comments.
    /// Required for ambiguous anchors; rejected if out of range.
    #[arg(long)]
    pub match_index: Option<usize>,

    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a comment is
    /// refused.
    #[arg(long)]
    pub unlink_media: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl AddInlineCommand {
    /// Reads input, embeds its images, resolves the anchor, and posts the
    /// inline comment.
    pub async fn execute(self) -> Result<()> {
        let content_type = ConfluenceContentType::from_blog_flag(self.blog);
        let (adf, api) = read_comment_with_images(
            CommentInput {
                file: self.file.as_deref(),
                format: self.format,
                write: CommentWrite::Add(content_type, &self.id),
                unlink_media: self.unlink_media,
            },
            Some(&self.id),
            self.upload_images,
            CommentTarget::Inline {
                content_type,
                id: &self.id,
                anchor_text: &self.anchor_text,
                match_index: self.match_index,
            },
        )
        .await?;
        let api = api_or_new(api)?;
        run_add_inline(
            &api,
            content_type,
            &self.id,
            &adf,
            &self.anchor_text,
            self.match_index,
            &mut io::stdout(),
        )
        .await
    }
}

/// Lists the replies of a comment.
#[derive(Parser)]
pub struct RepliesCommand {
    /// Comment ID.
    pub id: String,

    /// Whether the parent is a footer or inline comment (the Confluence API
    /// requires this to pick the right endpoint).
    #[arg(long, value_enum)]
    pub kind: CommentKindArg,

    /// Levels of footer replies to list (0 = every level, 1 = direct replies
    /// only). Listing a reply's own replies costs a request per reply. Inline
    /// threads have one level.
    #[arg(long, default_value_t = 0)]
    pub max_depth: u32,

    /// Maximum number of replies to display, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: usize,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl RepliesCommand {
    /// Fetches and displays the replies of a comment.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_list_replies(
            &api,
            &self.id,
            self.kind.into(),
            self.max_depth,
            self.limit,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Replies to a footer or inline comment.
#[derive(Parser)]
pub struct ReplyCommand {
    /// ID of the comment to reply to (from `comment list` or `comment replies`).
    pub comment_id: String,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Whether the comment is a footer or inline comment (the v2 API uses
    /// separate endpoints).
    #[arg(long, value_enum)]
    pub kind: CommentKindArg,

    /// Input format. `storage` sends the input as it is, as the body of a
    /// comment on Confluence Server or Data Center.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// Posts a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, a broken reference. Without it such a reply is
    /// refused.
    #[arg(long)]
    pub unlink_media: bool,

    /// ID of the page (or blog post) the comment is on. Needed only to embed
    /// images (`attachment:` references or `--upload-images`), which resolve
    /// against that page's attachments. Another ID is then refused, with
    /// nothing uploaded. For a comment on an attachment, give the page that
    /// holds the attachment.
    #[arg(long, value_parser = pasted_url::content_id)]
    pub page_id: Option<String>,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl ReplyCommand {
    /// Reads input, embeds its images, converts it to ADF, and posts the
    /// reply.
    pub async fn execute(self) -> Result<()> {
        let Some(format) = self.format.converted() else {
            let body = read_storage_comment(
                self.file.as_deref(),
                &[
                    (self.unlink_media, "--unlink-media"),
                    (self.upload_images, "--upload-images"),
                    (self.page_id.is_some(), "--page-id"),
                ],
            )?;
            let api = ConfluenceApi::new(create_client()?.0);
            return storage::run_reply(&api, &self.comment_id, self.kind.into(), &body).await;
        };
        let (adf, api) = read_comment_with_images(
            CommentInput {
                file: self.file.as_deref(),
                format,
                write: CommentWrite::Reply(self.kind.into(), &self.comment_id),
                unlink_media: self.unlink_media,
            },
            self.page_id.as_deref(),
            self.upload_images,
            CommentTarget::Reply {
                comment_id: &self.comment_id,
                kind: self.kind.into(),
            },
        )
        .await?;
        let api = api_or_new(api)?;
        run_reply_comment(
            &api,
            &self.comment_id,
            self.kind.into(),
            &adf,
            &mut io::stdout(),
        )
        .await
    }
}

/// Audits every inline comment on a page or blog post for anchor drift.
#[derive(Parser)]
pub struct AuditCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl AuditCommand {
    /// Fetches inline comments and the page or blog post ADF, then reports
    /// drift.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_audit(
            &api,
            ConfluenceContentType::from_blog_flag(self.blog),
            &self.id,
            &self.output,
        )
        .await
    }
}

/// Audits the inline comments of a page or blog post and prints the drift.
async fn run_audit(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    output: &OutputFormat,
) -> Result<()> {
    let drifts = api
        .hint_content_type(
            audit_inline_comments(api, content_type, id).await,
            content_type,
            id,
            BLOG_FLAG_CLI,
        )
        .await?;
    print_listing(&drifts, output, || drifts_listing(&drifts))
}

/// Moves an inline comment's anchor to a new run of text in the current-version
/// ADF and writes the page or blog post back.
#[derive(Parser)]
pub struct ReanchorCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// The inline comment ID to re-anchor.
    #[arg(long)]
    pub comment: String,

    /// Exact text on the current page or blog post to move the comment's
    /// anchor to.
    #[arg(long)]
    pub anchor_text: String,

    /// 1-based occurrence to anchor to when `--anchor-text` appears more than
    /// once on the page or blog post. Required for ambiguous anchors; rejected
    /// if out of range.
    #[arg(long)]
    pub match_index: Option<usize>,

    /// Re-anchors even though the draft in the Confluence editor differs from
    /// the page or blog post, discarding unpublished changes it may hold.
    /// Without it such a re-anchor is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would change without writing the page or blog post. Reads
    /// it and its comments and makes every check the re-anchor makes.
    #[arg(long)]
    pub dry_run: bool,
}

impl ReanchorCommand {
    /// Executes the re-anchor command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let content_type = ConfluenceContentType::from_blog_flag(self.blog);
        let on_editor_draft = if self.overwrite_editor_draft {
            OnEditorDraft::Overwrite
        } else {
            OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
        };
        let prompt = format!(
            "Re-anchor inline comment {} on {content_type} {} to {:?}? [y/N] ",
            self.comment, self.id, self.anchor_text
        );
        // An overridden draft check is warned of before the question, so the
        // preview is made then too.
        let preview_first = self.dry_run || (self.overwrite_editor_draft && !self.force);
        // The warnings already shown, which the re-anchor does not repeat.
        let mut shown = Vec::new();
        let dry_run_message = if preview_first {
            // Everything the re-anchor does short of writing the content, so
            // the preview fails when the re-anchor would.
            let preview = reanchor_inline_comment(
                api,
                content_type,
                &self.id,
                &self.comment,
                &self.anchor_text,
                self.match_index,
                on_editor_draft,
                true,
            )
            .await;
            let preview = api
                .hint_content_type(preview, content_type, &self.id, BLOG_FLAG_CLI)
                .await?;
            print_write_warnings(&preview.warnings);
            let message = describe_reanchor_preview(content_type, &self.id, &preview);
            shown = preview.warnings;
            message
        } else {
            String::new()
        };
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        match outcome {
            GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
            GuardOutcome::Proceed => {}
        }

        let outcome = reanchor_inline_comment(
            api,
            content_type,
            &self.id,
            &self.comment,
            &self.anchor_text,
            self.match_index,
            on_editor_draft,
            false,
        )
        .await;
        let outcome = api
            .hint_content_type(outcome, content_type, &self.id, BLOG_FLAG_CLI)
            .await?;
        // The re-anchor checks the draft itself, after the question: a warning
        // that is new since the preview is still shown.
        print_new_warnings(&outcome.warnings, &shown);
        safe_writeln!(
            writer,
            "Re-anchored inline comment {} to {:?}.",
            outcome.comment_id,
            outcome.new_anchor_text
        )?;
        Ok(())
    }
}

/// The `comment reanchor --dry-run` report.
fn describe_reanchor_preview(
    content_type: ConfluenceContentType,
    page_id: &str,
    preview: &ReanchorOutcome,
) -> String {
    let mut out = format!(
        "Would re-anchor inline comment {} on {content_type} {page_id} to {:?}.",
        preview.comment_id, preview.new_anchor_text
    );
    match &preview.previous_anchored_text {
        Some(text) => out.push_str(&format!("\n  Anchored now: {text:?}")),
        None => out.push_str("\n  Anchored now: nothing"),
    }
    if let Some(selection) = &preview.original_selection {
        out.push_str(&format!("\n  Originally highlighted: {selection:?}"));
    }
    out
}

/// Edits an existing comment's body on a Confluence page.
#[derive(Parser)]
pub struct EditCommand {
    /// Comment ID to edit (from `comment list`).
    pub comment_id: String,

    /// Whether the target is a footer or inline comment (the v2 API uses
    /// separate endpoints).
    #[arg(long, value_enum)]
    pub kind: CommentKindArg,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body of a
    /// comment on Confluence Server or Data Center.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// The `version` the new body was written from (from `comment list -o
    /// yaml`). The edit fails if the comment has changed since.
    #[arg(long, value_name = "VERSION")]
    pub expected_version: Option<u32>,

    /// Edits with a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which Confluence stores as
    /// `UNKNOWN_ATTACHMENT`, unlinking them. Without it such an edit is
    /// refused.
    #[arg(long)]
    pub unlink_media: bool,

    /// ID of the page (or blog post) the comment is on. Needed only to embed
    /// images (`attachment:` references or `--upload-images`), which resolve
    /// against that page's attachments. Another ID is then refused, with
    /// nothing uploaded. For a comment on an attachment, give the page that
    /// holds the attachment.
    #[arg(long, value_parser = pasted_url::content_id)]
    pub page_id: Option<String>,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl EditCommand {
    /// Reads input, embeds its images, converts it to ADF, and updates the
    /// comment.
    pub async fn execute(self) -> Result<()> {
        let Some(format) = self.format.converted() else {
            let body = read_storage_comment(
                self.file.as_deref(),
                &[
                    (self.unlink_media, "--unlink-media"),
                    (self.upload_images, "--upload-images"),
                    (self.page_id.is_some(), "--page-id"),
                ],
            )?;
            let api = ConfluenceApi::new(create_client()?.0);
            return storage::run_edit_comment(
                &api,
                &self.comment_id,
                self.kind.into(),
                &body,
                self.expected_version,
            )
            .await;
        };
        let (adf, api) = read_comment_with_images(
            CommentInput {
                file: self.file.as_deref(),
                format,
                write: CommentWrite::Edit(self.kind.into(), &self.comment_id),
                unlink_media: self.unlink_media,
            },
            self.page_id.as_deref(),
            self.upload_images,
            CommentTarget::Existing {
                comment_id: &self.comment_id,
                kind: self.kind.into(),
                expected_version: self.expected_version,
            },
        )
        .await?;
        let api = api_or_new(api)?;
        api.update_page_comment(
            &self.comment_id,
            self.kind.into(),
            &adf,
            self.expected_version,
        )
        .await?;
        safe_println!("Comment {} updated.", self.comment_id);
        Ok(())
    }
}

/// Deletes a comment from a Confluence page.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Comment ID to delete (from `comment list`).
    pub comment_id: String,

    /// Whether the target is a footer or inline comment (the v2 API uses
    /// separate endpoints).
    #[arg(long, value_enum)]
    pub kind: CommentKindArg,

    /// Deletes a comment that has replies, which is otherwise refused (dry run
    /// included, and with `--force`). Cloud keeps the replies: those of a footer
    /// comment move up a level, to the comment it replied to or to the top, and
    /// those of an inline comment become separate inline comments anchored to no
    /// text. On Server and Data Center they may be deleted too.
    #[arg(long)]
    pub orphan_replies: bool,

    /// Skips the confirmation prompt. The comment is still read, to check its
    /// kind and its replies.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the comment
    /// to name it and check its kind and its replies.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("comment ID", &self.comment_id)?;
        let kind: CommentKind = self.kind.into();
        let on_replies = if self.orphan_replies {
            OnReplies::Orphan
        } else {
            OnReplies::Refuse(Some("pass --orphan-replies"))
        };
        // Read the comment first, so the prompt and the dry run name it and say
        // what happens to its replies (rust-works/jiraiya#490, #496). `--force`
        // alone leaves the read to the delete, which makes the same check.
        let asked = if !self.force || self.dry_run {
            Some(
                api.comment_delete_target(&self.comment_id, kind, on_replies)
                    .await?,
            )
        } else {
            None
        };
        let (prompt, dry_run_message) = asked.as_ref().map_or_else(Default::default, |target| {
            let name = &target.name;
            match target.replies_notice() {
                Some(notice) => (
                    format!("Delete {name}? {notice} [y/N] "),
                    format!("Would delete {name}. {notice}"),
                ),
                None => (
                    format!("Delete {name}? [y/N] "),
                    format!("Would delete {name}."),
                ),
            }
        });
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        match outcome {
            GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
            GuardOutcome::Proceed => {}
        }

        // The delete reads the comment again, and refuses one edited while the
        // question waited (rust-works/jiraiya#728).
        let deleted = api
            .delete_page_comment_as_asked(&self.comment_id, kind, on_replies, asked.as_ref())
            .await?;
        safe_writeln!(writer, "Deleted comment {}.", self.comment_id)?;
        if let Some(note) = deleted.mark_note() {
            safe_writeln!(writer, "{note}")?;
        }
        // Replies the question did not name: under `--force`, or posted while
        // it waited.
        if !asked
            .as_ref()
            .is_some_and(|asked| asked.has_replies_of(&deleted))
        {
            let warnings: Vec<String> = deleted.replies_warning().into_iter().collect();
            print_write_warnings(&warnings);
        }
        Ok(())
    }
}

/// Resolves an inline comment on a Confluence page.
#[derive(Parser)]
pub struct ResolveCommand {
    /// Inline comment ID to resolve (from `comment list`).
    pub comment_id: String,
}

impl ResolveCommand {
    /// Resolves the inline comment.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        api.set_inline_comment_resolved(&self.comment_id, true)
            .await?;
        safe_println!("Resolved inline comment {}.", self.comment_id);
        Ok(())
    }
}

/// Reopens a resolved inline comment on a Confluence page.
#[derive(Parser)]
pub struct ReopenCommand {
    /// Inline comment ID to reopen (from `comment list`).
    pub comment_id: String,
}

impl ReopenCommand {
    /// Reopens the inline comment.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        api.set_inline_comment_resolved(&self.comment_id, false)
            .await?;
        safe_println!("Reopened inline comment {}.", self.comment_id);
        Ok(())
    }
}

/// Inline-comment drift reports as a listing: `table` shows a block for each;
/// `csv` and `plain` show a row for each.
fn drifts_listing(drifts: &[CommentDrift]) -> Listing {
    let columns = [
        "ID",
        "STATUS",
        "RESOLUTION",
        "ORIGINAL",
        "CURRENT",
        "SUGGESTED",
        "MATCHES",
    ];
    let rows = drifts.iter().map(|drift| {
        let matches = drift
            .suggested_new_anchor
            .as_ref()
            .map(|_| drift.suggested_match_count.unwrap_or(0).to_string());
        vec![
            Cell::new(&drift.comment_id),
            Cell::new(drift_label(drift.status)),
            Cell::new(drift.resolution_status.clone().unwrap_or_default()),
            Cell::new(&drift.original_selection),
            Cell::new(drift.current_anchored_text.clone().unwrap_or_default()),
            Cell::new(drift.suggested_new_anchor.clone().unwrap_or_default()),
            Cell::new(matches.unwrap_or_default()),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).text(render_drifts(drifts))
}

/// How a drift status reads.
fn drift_label(status: DriftStatus) -> &'static str {
    match status {
        DriftStatus::Ok => "OK",
        DriftStatus::Torn => "TORN",
        DriftStatus::MarkLost => "MARK LOST",
        DriftStatus::Drifted => "DRIFTED",
        DriftStatus::Unanchored => "UNANCHORED",
    }
}

/// Renders inline-comment drift reports in a readable format.
fn render_drifts(drifts: &[CommentDrift]) -> String {
    if drifts.is_empty() {
        return "No inline comments.\n".to_string();
    }

    let blocks: Vec<String> = drifts
        .iter()
        .map(|drift| {
            let status = drift_label(drift.status);
            let mut block = match &drift.resolution_status {
                Some(resolution) => {
                    format!("--- {} | {status} | {resolution} ---\n", drift.comment_id)
                }
                None => format!("--- {} | {status} ---\n", drift.comment_id),
            };
            block.push_str(&format!("  original:  {:?}\n", drift.original_selection));
            match &drift.current_anchored_text {
                Some(text) => block.push_str(&format!("  current:   {text:?}\n")),
                None if drift.status == DriftStatus::Unanchored => {
                    block.push_str("  current:   (anchored to no text)\n");
                }
                None => block.push_str("  current:   (mark not present)\n"),
            }
            if let Some(suggestion) = &drift.suggested_new_anchor {
                let count = drift.suggested_match_count.unwrap_or(0);
                block.push_str(&format!(
                    "  suggested: {suggestion:?} (appears {count}x in the current version)\n"
                ));
            }
            block
        })
        .collect();
    blocks.join("\n")
}

/// Where a comment body comes from and how it is checked.
#[derive(Clone)]
pub(crate) struct CommentInput<'a> {
    /// The input file, `None` or `-` for stdin.
    pub(crate) file: Option<&'a str>,
    /// Its format.
    pub(crate) format: ContentFormat,
    /// The write the body is for.
    pub(crate) write: CommentWrite<'a>,
    /// Whether media Confluence cannot find is unlinked rather than refused.
    pub(crate) unlink_media: bool,
}

/// What a comment with images to upload goes to, checked before the upload so
/// that a comment refused for it uploads nothing.
enum CommentTarget<'a> {
    /// A new footer comment on a page or blog post.
    Footer(ConfluenceContentType, &'a str),
    /// A new inline comment anchored to text of a page or blog post.
    Inline {
        content_type: ConfluenceContentType,
        id: &'a str,
        anchor_text: &'a str,
        match_index: Option<usize>,
    },
    /// A new reply to a comment.
    Reply {
        comment_id: &'a str,
        kind: CommentKind,
    },
    /// A new body for a comment.
    Existing {
        comment_id: &'a str,
        kind: CommentKind,
        expected_version: Option<u32>,
    },
}

impl CommentTarget<'_> {
    /// Whether the content `page_id` the images come from is the target's,
    /// returning its type. A new comment is added to `page_id` itself. A reply
    /// or an edit names a comment, which is read as the write reads it, and is
    /// refused unless it is on `page_id`.
    async fn check_images_from(
        &self,
        api: &ConfluenceApi,
        page_id: &str,
    ) -> Result<ConfluenceContentType> {
        match *self {
            Self::Footer(content_type, _) | Self::Inline { content_type, .. } => Ok(content_type),
            Self::Reply { comment_id, kind } => {
                api.check_comment_reply_images(comment_id, kind, page_id)
                    .await
            }
            Self::Existing {
                comment_id,
                kind,
                expected_version,
            } => {
                api.check_comment_update_images(comment_id, kind, expected_version, page_id)
                    .await
            }
        }
    }

    /// The `attachment:` references the comment being edited holds, which its
    /// new body `text` may keep. It is read only when `text` is ADF with such
    /// a reference.
    async fn stored_refs(&self, text: &str) -> Result<AttachmentRefs> {
        let Self::Existing {
            comment_id, kind, ..
        } = *self
        else {
            return Ok(AttachmentRefs::default());
        };
        AttachmentRefs::read_stored(&AttachmentRefs::of_json(text), || async {
            let api = ConfluenceApi::new(create_client()?.0);
            api.comment_adf(comment_id, kind).await
        })
        .await
    }

    /// Reads the content of a new comment as the write does: that it is there
    /// and is of the type named, and that the anchor picks one occurrence. A
    /// comment replied to or edited was read by [`Self::check_images_from`].
    async fn check(&self, api: &ConfluenceApi) -> Result<()> {
        match *self {
            Self::Footer(content_type, id) => {
                let read = api.content(content_type).get_content(id).await;
                api.hint_content_type(read, content_type, id, BLOG_FLAG_CLI)
                    .await
                    .map(drop)
            }
            Self::Inline {
                content_type,
                id,
                anchor_text,
                match_index,
            } => {
                let anchor = api
                    .resolve_anchor_in(content_type, id, anchor_text, match_index)
                    .await;
                api.hint_content_type(anchor, content_type, id, BLOG_FLAG_CLI)
                    .await
                    .map(drop)
            }
            Self::Reply { .. } | Self::Existing { .. } => Ok(()),
        }
    }
}

/// The API `made` holds, or one with a new client.
fn api_or_new(made: Option<ConfluenceApi>) -> Result<ConfluenceApi> {
    match made {
        Some(api) => Ok(api),
        None => Ok(ConfluenceApi::new(create_client()?.0)),
    }
}

/// Reads a comment body, embeds its images in page `page_id`
/// (`attachment:` references and, with `upload_images`, local paths) and
/// parses it ([`parse_comment_text`]).
///
/// A body with nothing to embed is parsed before any client is made, and
/// `None` comes back for the API; otherwise the API the embedding used comes
/// back. Embedding needs `page_id`: without it such a body is refused. A reply
/// or an edit is refused unless its comment is on `page_id`, before anything is
/// looked up or uploaded there. Nothing is uploaded for a body that does not
/// parse, or a `target` that would refuse it.
async fn read_comment_with_images(
    input: CommentInput<'_>,
    page_id: Option<&str>,
    upload_images: bool,
    target: CommentTarget<'_>,
) -> Result<(ValidatedAdfDocument, Option<ConfluenceApi>)> {
    let text = read_input(input.file)?;
    if !matches!(input.format, ContentFormat::Jfm) || !has_embeddable_images(&text, upload_images) {
        let stored = target.stored_refs(&text).await?;
        return Ok((parse_comment_over(&text, input, &stored)?, None));
    }
    let Some(page_id) = page_id else {
        anyhow::bail!(
            "Embedding images in a comment needs `--page-id`, the page or blog post the comment \
             is on: its attachments are what `attachment:` names and where `--upload-images` uploads. \
             Nothing was sent"
        );
    };
    let (client, _instance_url) = create_client()?;
    let api = ConfluenceApi::new(client);
    let content_type = target.check_images_from(&api, page_id).await?;
    let store = ConfluenceAttachmentStore::new(&api, page_id).of_type(content_type);
    let (api_ref, checked) = (&api, input.clone());
    let embedded = embed_input_images(
        &store,
        text,
        input.file,
        upload_images,
        false,
        None,
        |preview| async move {
            parse_comment_text(&preview, checked)?;
            target.check(api_ref).await
        },
    )
    .await?;
    let adf = parse_comment_text(&embedded.markdown, input)?;
    Ok((adf, Some(api)))
}

/// Reads the body of a comment in storage format, refusing the `flags` that
/// do not apply to it, before any credential is needed.
fn read_storage_comment(file: Option<&str>, flags: &[(bool, &str)]) -> Result<String> {
    if let Some((_, flag)) = flags.iter().find(|(given, _)| *given) {
        anyhow::bail!("{flag} does not apply to --format storage, which sends the body as it is");
    }
    let body = read_input(file)?;
    check_comment_body_storage(&body)?;
    Ok(body)
}

/// Parses comment `text` read from `input.file` into a validated ADF document.
///
/// Shared by `comment add`, `add-inline`, `reply` and `edit`, so they accept
/// the same input formats: JFM with frontmatter, raw markdown, or pre-built
/// ADF JSON. A blank body is refused (see [`check_comment_body`]). A body
/// holding media Confluence cannot find is refused for `input.write`, or
/// warned of with `input.unlink_media` (see [`check_comment_unknown_media`]).
fn parse_comment_text(text: &str, input: CommentInput<'_>) -> Result<ValidatedAdfDocument> {
    parse_comment_over(text, input, &AttachmentRefs::default())
}

/// [`parse_comment_text`] of the new body of a comment that holds the
/// `attachment:` references in `stored`, which ADF input may keep.
pub(crate) fn parse_comment_over(
    text: &str,
    input: CommentInput<'_>,
    stored: &AttachmentRefs,
) -> Result<ValidatedAdfDocument> {
    let CommentInput {
        file,
        format,
        write,
        unlink_media,
    } = input;

    let validated: ValidatedAdfDocument = match format {
        ContentFormat::Jfm => body_to_validated_adf(text)?,
        ContentFormat::Adf => {
            refuse_view(text)?;
            let adf: AdfDocument =
                serde_json::from_str(text).context("Failed to parse ADF JSON input")?;
            ValidatedAdfDocument::try_new_over(adf, None, stored)?
        }
    };
    check_comment_body(&validated, &input_name(file))?;
    check_body(&validated, LinkWrite::Comment)?;
    let on_unknown = if unlink_media {
        OnUnknownMedia::Unlink
    } else {
        OnUnknownMedia::Refuse(Some("pass --unlink-media"))
    };
    for warning in check_comment_unknown_media(&validated, write, on_unknown)? {
        warnings::report(warning);
    }
    Ok(validated)
}

/// Fetches and displays comments for a page or blog post.
async fn run_list_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindFilter,
    limit: usize,
    output: &OutputFormat,
) -> Result<()> {
    let comments = api
        .hint_content_type(
            fetch_comments(api, content_type, id, kind).await,
            content_type,
            id,
            BLOG_FLAG_CLI,
        )
        .await?;
    print_limited_comments(comments, limit, output)
}

/// The comments of `kind` on a page or blog post. With
/// [`CommentKindFilter::All`], both kinds are merged and sorted by creation
/// time; otherwise they are in Confluence's order.
pub(crate) async fn fetch_comments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    kind: CommentKindFilter,
) -> Result<Vec<ConfluenceComment>> {
    let of = |kind| api.get_comments_of(content_type, id, kind);
    Ok(match kind {
        CommentKindFilter::Footer => of(CommentKind::Footer).await?,
        CommentKindFilter::Inline => of(CommentKind::Inline).await?,
        CommentKindFilter::All => {
            let mut footer = of(CommentKind::Footer).await?;
            let inline = of(CommentKind::Inline).await?;
            footer.extend(inline);
            footer.sort_by(|a, b| a.created.cmp(&b.created));
            footer
        }
    })
}

/// Keeps the first `limit` comments, 0 keeping them all, and says what was
/// left out, if anything.
pub(crate) fn limit_comments(
    comments: &mut Vec<ConfluenceComment>,
    limit: usize,
) -> Option<String> {
    let total = comments.len();
    if limit == 0 || total <= limit {
        return None;
    }
    comments.truncate(limit);
    Some(format!("Showing {limit} of {total} comments"))
}

/// Prints at most `limit` comments, with a note on stderr when some are left
/// out.
fn print_limited_comments(
    mut comments: Vec<ConfluenceComment>,
    limit: usize,
    output: &OutputFormat,
) -> Result<()> {
    let omitted = limit_comments(&mut comments, limit);
    print_listing(&comments, output, || comments_listing(&comments))?;
    if let Some(omitted) = omitted {
        safe_eprintln!("{omitted}; pass --limit 0 for all of them.");
    }
    Ok(())
}

/// Fetches and displays the replies of a single comment, `max_depth` levels
/// deep (0 for all), with a note on stderr when some are left out.
async fn run_list_replies(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    max_depth: u32,
    limit: usize,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let (replies, more) = api
        .get_comment_reply_tree(comment_id, kind, max_depth, limit)
        .await?;
    write_listing(&replies, output, writer, || comments_listing(&replies))?;
    if more {
        safe_eprintln!(
            "{}; pass --limit 0 for all of them.",
            replies_left_out(limit)
        );
    }
    Ok(())
}

/// The note on a replies listing that stopped at `limit`: the walk stops
/// there, so how many more there are is not known.
pub(crate) fn replies_left_out(limit: usize) -> String {
    format!("Showing the first {limit} replies")
}

/// Posts a footer comment to a page or blog post and reports the new
/// comment's ID.
async fn run_add_comment(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    adf: &ValidatedAdfDocument,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let added = api.add_comment_to(content_type, id, adf).await;
    let comment_id = api
        .hint_content_type(added, content_type, id, BLOG_FLAG_CLI)
        .await?;
    safe_writeln!(
        writer,
        "{}",
        describe_added_comment(comment_id.as_deref(), content_type, id)
    )?;
    Ok(())
}

/// Anchors an inline comment to `anchor_text` (its `match_index`th
/// occurrence, 1-based) on a page or blog post, posts it, and reports the new
/// comment's ID.
async fn run_add_inline(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    adf: &ValidatedAdfDocument,
    anchor_text: &str,
    match_index: Option<usize>,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let added = async {
        let anchor = api
            .resolve_anchor_in(content_type, id, anchor_text, match_index)
            .await?;
        run_add_inline_comment(api, content_type, id, adf, &anchor, writer).await
    }
    .await;
    api.hint_content_type(added, content_type, id, BLOG_FLAG_CLI)
        .await
}

/// Posts an inline comment to a page or blog post and reports the new
/// comment's ID.
async fn run_add_inline_comment(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    adf: &ValidatedAdfDocument,
    anchor: &InlineAnchor,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let comment_id = api
        .add_inline_comment_to(content_type, id, adf, anchor)
        .await?;
    safe_writeln!(
        writer,
        "{}",
        describe_added_inline_comment(comment_id.as_deref(), content_type, id, anchor)
    )?;
    Ok(())
}

/// What `comment add` reports: the new footer comment's ID, or that
/// Confluence did not name it.
pub(crate) fn describe_added_comment(
    comment_id: Option<&str>,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> String {
    describe_added("footer", comment_id, content_type, page_id, String::new())
}

/// What `comment add-inline` reports: the new inline comment's ID, or that
/// Confluence did not name it, and the text it is anchored to.
pub(crate) fn describe_added_inline_comment(
    comment_id: Option<&str>,
    content_type: ConfluenceContentType,
    page_id: &str,
    anchor: &InlineAnchor,
) -> String {
    let anchored = format!(
        ", anchored to {:?} (occurrence {} of {})",
        anchor.text,
        anchor.match_index + 1,
        anchor.match_count
    );
    describe_added("inline", comment_id, content_type, page_id, anchored)
}

/// `Added <kind> comment <ID> to page <PAGE><detail>.` (or `to blog post`),
/// saying so when the ID is unknown.
fn describe_added(
    kind: &str,
    comment_id: Option<&str>,
    content_type: ConfluenceContentType,
    page_id: &str,
    detail: String,
) -> String {
    match comment_id {
        Some(comment_id) => {
            format!("Added {kind} comment {comment_id} to {content_type} {page_id}{detail}.")
        }
        None => format!(
            "Added {kind} comment to {content_type} {page_id}{detail}. Confluence did not return \
             its ID; `comment list` (MCP: `confluence_comment_list`) shows it."
        ),
    }
}

/// Posts a reply to a comment and reports the new comment's ID.
async fn run_reply_comment(
    api: &ConfluenceApi,
    comment_id: &str,
    kind: CommentKind,
    adf: &ValidatedAdfDocument,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let reply = api.add_comment_reply(comment_id, kind, adf).await?;
    safe_writeln!(writer, "{}", describe_reply(&reply))?;
    Ok(())
}

/// What `comment reply` reports: the new comment's ID, the thread it joined
/// when that is not the comment named, and a resolved thread that stays so.
pub(crate) fn describe_reply(reply: &CommentReply) -> String {
    let replies = format!(
        "`jiraiya confluence comment replies {} --kind {}`",
        reply.parent_id, reply.kind
    );
    let mut out = reply_headline(reply, &replies);
    for note in reply_notes(reply, "`jiraiya confluence comment reopen`") {
        out.push('\n');
        out.push_str(&note);
    }
    out
}

/// `Added reply <ID> to <kind> comment <PARENT>.`, saying so when the ID is
/// unknown and pointing at `replies` (the surface's call that lists the
/// replies of the comment the reply was attached to) to find it.
pub(crate) fn reply_headline(reply: &CommentReply, replies: &str) -> String {
    match &reply.id {
        Some(id) => format!(
            "Added reply {id} to {} comment {}.",
            reply.kind, reply.parent_id
        ),
        None => format!(
            "Added reply to {} comment {}. Confluence did not return its ID; \
             {replies} shows it.",
            reply.kind, reply.parent_id
        ),
    }
}

/// Notes on where a reply landed: the thread an inline reply to a reply joined, and
/// a resolved thread that the reply left resolved, which `reopen` (the
/// surface's reopen command) reopens.
pub(crate) fn reply_notes(reply: &CommentReply, reopen: &str) -> Vec<String> {
    let mut notes = Vec::new();
    if reply.parent_id != reply.requested_parent_id {
        notes.push(format!(
            "Comment {} is a reply, so the reply joined the thread of comment {}.",
            reply.requested_parent_id, reply.parent_id
        ));
    }
    if reply.thread_resolution_status.as_deref() == Some("resolved") {
        notes.push(format!(
            "The thread stays resolved; {reopen} on comment {} reopens it.",
            reply.parent_id
        ));
    }
    if reply.thread_status_unknown {
        notes.push(format!(
            "Comment {} could not be read, so whether the thread is resolved is unknown; \
             a reply leaves a resolved thread resolved, and {reopen} on comment {} reopens it.",
            reply.parent_id, reply.parent_id
        ));
    }
    notes
}

/// Comments as a listing: `table` shows a block for each (see
/// [`render_comments`]); `csv` and `plain` show a row for each, with the whole
/// body.
fn comments_listing(comments: &[ConfluenceComment]) -> Listing {
    let columns = [
        "ID",
        "AUTHOR",
        "CREATED",
        "KIND",
        "RESOLUTION",
        "UPDATED",
        "REPLY TO",
        "ANCHOR",
        "BODY",
    ];
    let rows = comments.iter().map(|comment| {
        vec![
            Cell::new(&comment.id),
            Cell::new(&comment.author),
            Cell::new(&comment.created),
            Cell::new(comment.kind.to_string()),
            Cell::new(comment.resolution_status.clone().unwrap_or_default()),
            Cell::new(comment.updated.clone().unwrap_or_default()),
            Cell::new(comment.parent_comment_id.clone().unwrap_or_default()),
            Cell::new(
                comment
                    .inline_original_selection
                    .clone()
                    .unwrap_or_default(),
            ),
            Cell::new(format_comment_body(&comment.body_adf)),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).text(render_comments(comments))
}

/// Renders comments for display. Each header leads with the comment ID, which
/// the edit, delete, resolve and replies commands take, and a reply's ends
/// with the comment it answers. Inline comments show their anchored text
/// (`inline_original_selection`) beneath the header when present.
fn render_comments(comments: &[ConfluenceComment]) -> String {
    if comments.is_empty() {
        return "No comments.\n".to_string();
    }

    let blocks: Vec<String> = comments
        .iter()
        .map(|comment| {
            let mut header = format!(
                "ID {} | {} | {} | {}",
                comment.id,
                comment.author,
                format_timestamp(&comment.created),
                comment.kind,
            );
            if let Some(resolution) = &comment.resolution_status {
                header = format!("{header} | {resolution}");
            }
            if let Some(updated) = &comment.updated {
                header = format!("{header} | updated {}", format_timestamp(updated));
            }
            if let Some(parent) = &comment.parent_comment_id {
                header = format!("{header} | reply to {parent}");
            }
            let anchor_line = comment
                .inline_original_selection
                .as_deref()
                .filter(|anchor| !anchor.is_empty())
                .map(|anchor| format!("Anchor: \"{}\"\n", terminal::line(anchor)))
                .unwrap_or_default();
            format!(
                "--- {} ---\n{anchor_line}{}\n",
                terminal::line(&header),
                format_comment_body(&comment.body_adf)
            )
        })
        .collect();
    blocks.join("\n")
}

/// Formats a comment body for display.
fn format_comment_body(body_adf: &Option<serde_json::Value>) -> String {
    match render_comment_body_jfm(body_adf.as_ref()) {
        Ok(Some(md)) => md,
        Ok(None) => "[empty]".to_string(),
        Err(_) => "[ADF content]".to_string(),
    }
}

/// Formats an ISO 8601 timestamp to a shorter display format.
fn format_timestamp(ts: &str) -> &str {
    // Return just the date+time portion (before the timezone offset or milliseconds)
    // e.g., "2026-04-01T10:00:00.000Z" -> "2026-04-01T10:00:00"
    ts.split('.').next().unwrap_or(ts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_comment(
        id: &str,
        author: &str,
        body_adf: Option<serde_json::Value>,
    ) -> ConfluenceComment {
        ConfluenceComment {
            id: id.to_string(),
            author: author.to_string(),
            kind: CommentKind::Footer,
            body_adf,
            created: "2026-04-01T10:30:00.000Z".to_string(),
            version: None,
            updated: None,
            updated_by: None,
            resolution_status: None,
            inline_marker_ref: None,
            inline_original_selection: None,
            parent_comment_id: None,
        }
    }

    fn sample_inline_comment(
        id: &str,
        author: &str,
        body_adf: Option<serde_json::Value>,
    ) -> ConfluenceComment {
        ConfluenceComment {
            id: id.to_string(),
            author: author.to_string(),
            kind: CommentKind::Inline,
            body_adf,
            created: "2026-04-02T10:30:00.000Z".to_string(),
            version: None,
            updated: None,
            updated_by: None,
            resolution_status: None,
            inline_marker_ref: Some("marker-1".to_string()),
            inline_original_selection: Some("original highlighted text".to_string()),
            parent_comment_id: None,
        }
    }

    // ── print_comments ─────────────────────────────────────────────

    #[test]
    fn comments_listing_without_comments() {
        let listing = comments_listing(&[]);
        assert_eq!(listing.table_view(), "No comments.\n");
        assert_eq!(
            listing.csv_view(),
            "\"ID\",AUTHOR,CREATED,KIND,RESOLUTION,UPDATED,REPLY TO,ANCHOR,BODY\r\n"
        );
    }

    #[test]
    fn comments_listing_with_adf_body() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello world"}]}]
        });
        let comments = vec![sample_comment("1", "Alice", Some(adf))];
        assert_eq!(
            comments_listing(&comments).plain_view(),
            "1\tAlice\t2026-04-01T10:30:00.000Z\tfooter\t\t\t\t\tHello world\n"
        );
    }

    #[test]
    fn comments_listing_with_null_body() {
        let comments = vec![sample_comment("1", "Bob", None)];
        assert!(comments_listing(&comments).table_view().contains("[empty]"));
    }

    #[test]
    fn comments_listing_with_invalid_adf() {
        let invalid = serde_json::json!({"not": "adf"});
        let comments = vec![sample_comment("1", "Carol", Some(invalid))];
        assert!(comments_listing(&comments)
            .csv_view()
            .ends_with(",[ADF content]\r\n"));
    }

    #[test]
    fn comments_listing_orders_its_columns() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "First, quoted"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "Second"}]}
            ]
        });
        let mut reply = sample_inline_comment("2", "Bob", None);
        reply.resolution_status = Some("resolved".to_string());
        reply.updated = Some("2026-04-03T10:30:00.000Z".to_string());
        reply.parent_comment_id = Some("1".to_string());
        let comments = vec![sample_comment("1", "Alice", Some(adf)), reply];
        assert_eq!(
            comments_listing(&comments).csv_view(),
            "\"ID\",AUTHOR,CREATED,KIND,RESOLUTION,UPDATED,REPLY TO,ANCHOR,BODY\r\n\
             1,Alice,2026-04-01T10:30:00.000Z,footer,,,,,\"First, quoted\n\nSecond\"\r\n\
             2,Bob,2026-04-02T10:30:00.000Z,inline,resolved,2026-04-03T10:30:00.000Z,1,original highlighted text,[empty]\r\n"
        );
    }

    #[test]
    fn rendered_comments_show_their_ids() {
        let comments = vec![
            sample_comment("10001", "Alice", None),
            sample_inline_comment("10002", "Bob", None),
        ];
        assert_eq!(
            render_comments(&comments),
            "--- ID 10001 | Alice | 2026-04-01T10:30:00 | footer ---\n[empty]\n\n\
             --- ID 10002 | Bob | 2026-04-02T10:30:00 | inline ---\n\
             Anchor: \"original highlighted text\"\n[empty]\n"
        );
        assert_eq!(render_comments(&[]), "No comments.\n");
    }

    #[test]
    fn rendered_comments_sanitize_and_omit_empty_inline_anchor() {
        let mut multiline = sample_inline_comment("1", "Alice", None);
        multiline.inline_original_selection = Some("first\nsecond\x1b[31m".to_string());
        let mut empty_anchor = sample_inline_comment("2", "Bob", None);
        empty_anchor.inline_original_selection = Some(String::new());
        let mut unanchored = sample_inline_comment("3", "Carol", None);
        unanchored.inline_original_selection = None;

        assert_eq!(
            render_comments(&[multiline, empty_anchor, unanchored]),
            "--- ID 1 | Alice | 2026-04-02T10:30:00 | inline ---\n\
             Anchor: \"first second[31m\"\n[empty]\n\n\
             --- ID 2 | Bob | 2026-04-02T10:30:00 | inline ---\n[empty]\n\n\
             --- ID 3 | Carol | 2026-04-02T10:30:00 | inline ---\n[empty]\n"
        );
    }

    // ── format_comment_body ─────────────────────────────────────────

    #[test]
    fn format_body_none() {
        assert_eq!(format_comment_body(&None), "[empty]");
    }

    #[test]
    fn format_body_valid_adf_with_text() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}]
        });
        let result = format_comment_body(&Some(adf));
        assert_eq!(result, "Hello");
    }

    #[test]
    fn format_body_valid_adf_empty_content() {
        let adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let result = format_comment_body(&Some(adf));
        assert_eq!(result, "[empty]");
    }

    #[test]
    fn format_body_invalid_adf() {
        let invalid = serde_json::json!({"not": "adf"});
        assert_eq!(format_comment_body(&Some(invalid)), "[ADF content]");
    }

    // ── format_timestamp ───────────────────────────────────────────

    #[test]
    fn format_timestamp_with_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:30:00.000Z"),
            "2026-04-01T10:30:00"
        );
    }

    #[test]
    fn format_timestamp_without_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:30:00"),
            "2026-04-01T10:30:00"
        );
    }

    #[test]
    fn format_timestamp_empty() {
        assert_eq!(format_timestamp(""), "");
    }

    // ── parse_comment_text ─────────────────────────────────────────

    /// [`parse_comment_text`] of a file, for a new comment on a page, without
    /// the override.
    fn parse_as_add(file: Option<&str>, format: ContentFormat) -> Result<ValidatedAdfDocument> {
        let input = CommentInput {
            file,
            format,
            write: CommentWrite::Add(ConfluenceContentType::Page, "12345"),
            unlink_media: false,
        };
        parse_comment_text(&read_input(file)?, input)
    }

    #[test]
    fn parse_input_raw_markdown() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        fs::write(&file_path, "Hello **world**\n").unwrap();

        let adf = parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap();
        assert!(!adf.content.is_empty());
    }

    #[test]
    fn parse_input_reports_what_confluence_changes_in_links() {
        // Issues #124 and #204: a comment body warns about its links.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        fs::write(&file_path, "[a](https://example.com \"t\") [b](tel:+1)\n").unwrap();
        let (adf, warnings) = crate::atlassian::warnings::collect_sync(|| {
            parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm)
        });
        adf.unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("link titles"), "{warnings:?}");
        assert!(warnings[1].contains("\"b\" as `#`"), "{warnings:?}");
    }

    #[test]
    fn parse_input_reports_a_bare_fragment_as_a_comment_stores_it() {
        // Issue #292: a comment replaces a bare fragment with its own address.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        fs::write(&file_path, "See [top](#top) and [page](/wiki/x#top)\n").unwrap();
        let (adf, warnings) = crate::atlassian::warnings::collect_sync(|| {
            parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm)
        });
        adf.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("\"top\" with the comment's own address"),
            "{warnings:?}"
        );
    }

    #[test]
    fn parse_input_reports_media_a_comment_rewrites() {
        // Issue #724: a comment moves an inline file out of its text, and
        // replaces an external inline node.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        fs::write(
            &file_path,
            "a :media-inline[]{type=file id=f-1 collection=c} b \
             :media-inline[]{type=external url=https://example.com/a.png}\n",
        )
        .unwrap();
        let (adf, warnings) = crate::atlassian::warnings::collect_sync(|| {
            parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm)
        });
        adf.unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("1 inline file (with file ID \"f-1\") will not stay"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("`inline-external-image` macro"),
            "{warnings:?}"
        );
    }

    #[test]
    fn parse_input_reports_a_link_a_comment_drops_from_a_media_group() {
        // Issue #738.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.json");
        fs::write(
            &file_path,
            r#"{"version":1,"type":"doc","content":[{"type":"mediaGroup","content":[
                {"type":"media","attrs":{"type":"file","id":"f-1","collection":"c"},
                 "marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}]}]}"#,
        )
        .unwrap();
        let (adf, warnings) = crate::atlassian::warnings::collect_sync(|| {
            parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Adf)
        });
        adf.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("the `link` mark of 1 `media` node (with file ID \"f-1\")"),
            "{warnings:?}"
        );
    }

    #[test]
    fn parse_input_refuses_a_control_character_confluence_refuses() {
        // Issue #253, for either format.
        let temp_dir = tempfile::tempdir().unwrap();
        let jfm = temp_dir.path().join("comment.md");
        fs::write(&jfm, "[docs](<https://example.com/a\u{1}b>)\n").unwrap();
        let adf = temp_dir.path().join("comment.json");
        fs::write(
            &adf,
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"docs","marks":[{"type":"link","attrs":{"href":"a\u0001b"}}]}]}]}"#,
        )
        .unwrap();
        for (file, format) in [(&jfm, ContentFormat::Jfm), (&adf, ContentFormat::Adf)] {
            let err = parse_as_add(Some(file.to_str().unwrap()), format)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the link \"docs\" holds U+0001 in its `href`"),
                "{err}"
            );
        }
    }

    #[test]
    fn parse_input_jfm_with_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        let content =
            "---\ntype: confluence\ninstance: https://org.atlassian.net\nid: \"12345\"\ntitle: Test\nspace_key: ENG\n---\n\nComment body\n";
        fs::write(&file_path, content).unwrap();

        let adf = parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap();
        assert!(!adf.content.is_empty());
    }

    #[test]
    fn parse_input_jfm_never_sends_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.md");
        let parse = |content: &str| {
            fs::write(&file_path, content).unwrap();
            parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap()
        };
        let body = parse("Comment body\n");
        let document =
            "---\ntype: confluence\ninstance: https://org.atlassian.net\n---\n\nComment body\n";
        for input in [
            format!("\u{feff}{document}"),
            format!("\n{document}"),
            document.replace('\n', "\r\n"),
        ] {
            assert_eq!(parse(&input), body, "{input:?}");
        }
        // Markdown that starts with a rule is not a document.
        assert_eq!(parse("---\n\nComment body\n").content[0].node_type, "rule");
    }

    #[test]
    fn parse_input_adf_format() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("comment.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let adf = parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Adf).unwrap();
        assert_eq!(adf.content.len(), 1);
    }

    #[test]
    fn parse_input_invalid_adf() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.json");
        fs::write(&file_path, "not json").unwrap();

        assert!(parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Adf).is_err());
    }

    #[test]
    fn parse_input_jfm_rejects_invalid_adf_nesting() {
        // Issue #714: JFM that converts to invalid ADF (panel→expand) must
        // be rejected at parse time, before the API call.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.md");
        fs::write(
            &file_path,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        )
        .unwrap();

        let err = parse_as_add(Some(file_path.to_str().unwrap()), ContentFormat::Jfm).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    // ── CommentCommand dispatch ────────────────────────────────────

    #[test]
    fn comment_command_list_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::List(ListCommand {
                id: "12345".to_string(),
                blog: false,
                kind: CommentKindFilter::All,
                limit: 25,
                output: OutputFormat::Table,
                format: None,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::List(_)));
    }

    #[test]
    fn comment_command_add_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Add(AddCommand {
                id: "12345".to_string(),
                blog: false,
                file: None,
                format: ConfluenceWriteFormat::Jfm,
                unlink_media: false,
                upload_images: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Add(_)));
    }

    #[test]
    fn comment_command_add_inline_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::AddInline(AddInlineCommand {
                id: "12345".to_string(),
                blog: false,
                file: None,
                format: ContentFormat::Jfm,
                anchor_text: "phrase".to_string(),
                match_index: None,
                unlink_media: false,
                upload_images: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::AddInline(_)));
    }

    #[test]
    fn comment_command_replies_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Replies(RepliesCommand {
                id: "abc".to_string(),
                kind: CommentKindArg::Inline,
                max_depth: 0,
                limit: 25,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Replies(_)));
    }

    // ── CommentKindArg → CommentKind conversion ────────────────────

    #[test]
    fn comment_kind_arg_into_footer() {
        let k: CommentKind = CommentKindArg::Footer.into();
        assert_eq!(k, CommentKind::Footer);
    }

    #[test]
    fn comment_kind_arg_into_inline() {
        let k: CommentKind = CommentKindArg::Inline.into();
        assert_eq!(k, CommentKind::Inline);
    }

    // ── edit / delete / resolve / reopen ───────────────────────────

    #[test]
    fn comment_command_edit_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Edit(EditCommand {
                expected_version: None,
                comment_id: "555".to_string(),
                kind: CommentKindArg::Footer,
                file: None,
                format: ConfluenceWriteFormat::Jfm,
                unlink_media: false,
                page_id: None,
                upload_images: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Edit(_)));
    }

    #[test]
    fn comment_command_delete_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Delete(DeleteCommand {
                comment_id: "555".to_string(),
                kind: CommentKindArg::Inline,
                orphan_replies: false,
                force: false,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Delete(_)));
    }

    #[test]
    fn comment_command_resolve_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Resolve(ResolveCommand {
                comment_id: "555".to_string(),
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Resolve(_)));
    }

    #[test]
    fn comment_command_reopen_variant() {
        let cmd = CommentCommand {
            command: CommentSubcommands::Reopen(ReopenCommand {
                comment_id: "555".to_string(),
            }),
        };
        assert!(matches!(cmd.command, CommentSubcommands::Reopen(_)));
    }

    #[tokio::test]
    async fn delete_comment_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "footer").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let cmd = DeleteCommand {
            comment_id: "555".to_string(),
            kind: CommentKindArg::Footer,
            orphan_replies: false,
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted comment 555."));
    }

    /// Answers the reads of `kind` comment 555 on page 12345, which has no
    /// replies, that a delete makes (rust-works/jiraiya#490, #496).
    async fn mount_comment(server: &wiremock::MockServer, kind: &str) {
        mount_thread(server, kind, &[]).await;
    }

    /// [`mount_comment`] for a comment with the replies `replies`.
    async fn mount_thread(server: &wiremock::MockServer, kind: &str, replies: &[&str]) {
        let route = format!("/wiki/api/v2/{kind}-comments/555");
        crate::test_support::mount_delete_target(
            server,
            &route,
            serde_json::json!({"id": "555", "pageId": "12345"}),
        )
        .await;
        let results: Vec<_> = replies
            .iter()
            .map(|id| serde_json::json!({"id": id}))
            .collect();
        crate::test_support::mount_delete_target(
            server,
            &format!("{route}/children"),
            serde_json::json!({"results": results}),
        )
        .await;
    }

    /// Runs `comment delete 555` with `answer` on standard input, returning
    /// its result and output.
    async fn delete_555(
        server: &wiremock::MockServer,
        kind: CommentKindArg,
        orphan_replies: bool,
        force: bool,
        dry_run: bool,
        answer: &str,
    ) -> (Result<()>, String) {
        let api = mock_api(server);
        let mut input = std::io::Cursor::new(answer.as_bytes().to_vec());
        let mut output = Vec::<u8>::new();
        let result = DeleteCommand {
            comment_id: "555".to_string(),
            kind,
            orphan_replies,
            force,
            dry_run,
        }
        .execute_with_io(&api, &mut input, &mut output)
        .await;
        (result, String::from_utf8(output).unwrap())
    }

    /// rust-works/jiraiya#496: `--force` skips the question, not the check of
    /// the kind.
    #[tokio::test]
    async fn delete_comment_force_refuses_the_wrong_kind() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "footer").await;
        let (result, out) =
            delete_555(&server, CommentKindArg::Inline, false, true, false, "").await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Comment 555 is a footer comment, not an inline comment, so nothing was deleted; \
             give its kind as footer"
        );
        assert!(out.is_empty(), "{out}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#496: a comment with replies is refused on every
    /// path without `--orphan-replies`.
    #[tokio::test]
    async fn delete_comment_with_replies_needs_orphan_replies() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "footer", &["556"]).await;
        for (force, dry_run) in [(false, false), (false, true), (true, false), (true, true)] {
            let (result, out) = delete_555(
                &server,
                CommentKindArg::Footer,
                false,
                force,
                dry_run,
                "y\n",
            )
            .await;
            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "Not deleting footer comment 555 on page 12345: it has 1 direct reply (556)."
                ),
                "{err}"
            );
            assert!(
                err.ends_with("To delete it anyway, pass --orphan-replies"),
                "{err}"
            );
            assert!(out.is_empty(), "{out}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_orphan_replies_says_what_happens_to_them_before_deleting() {
        let server = wiremock::MockServer::start().await;
        mount_thread(&server, "footer", &["556", "557"]).await;
        let notice = "It has 2 direct replies (556, 557). Confluence does not delete the replies \
                      with it, but makes them top-level comments, keeping their own replies, with \
                      the time of the delete as their creation time.";

        let (result, out) =
            delete_555(&server, CommentKindArg::Footer, true, false, true, "").await;
        result.unwrap();
        assert_eq!(
            out,
            format!("Would delete footer comment 555 on page 12345. {notice}\n")
        );
        let (result, out) =
            delete_555(&server, CommentKindArg::Footer, true, false, false, "n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            format!("Delete footer comment 555 on page 12345? {notice} [y/N] Cancelled.\n")
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_orphan_replies_deletes_once_allowed() {
        for (force, answer) in [(false, "y\n"), (true, "")] {
            let server = wiremock::MockServer::start().await;
            mount_thread(&server, "inline", &["556"]).await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            let (result, out) =
                delete_555(&server, CommentKindArg::Inline, true, force, false, answer).await;
            result.unwrap();
            assert!(out.ends_with("Deleted comment 555.\n"), "{out}");
        }
    }

    /// rust-works/jiraiya#683: Cloud leaves the mark of a deleted inline
    /// comment in the body, so the delete says so, after it and not before.
    #[tokio::test]
    async fn delete_comment_says_the_highlight_mark_stays() {
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_delete_target(
                &server,
                "/wiki/api/v2/inline-comments/555",
                serde_json::json!({
                    "id": "555", "pageId": "12345",
                    "properties": {"inlineMarkerRef": "m-1"}
                }),
            )
            .await;
            crate::test_support::mount_delete_target(
                &server,
                "/wiki/api/v2/inline-comments/555/children",
                serde_json::json!({"results": []}),
            )
            .await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(u64::from(!dry_run))
                .mount(&server)
                .await;
            let (result, out) =
                delete_555(&server, CommentKindArg::Inline, false, true, dry_run, "").await;
            result.unwrap();
            if dry_run {
                assert_eq!(out, "Would delete inline comment 555 on page 12345.\n");
            } else {
                assert!(
                    out.starts_with(
                        "Deleted comment 555.\nConfluence leaves the body on page 12345 as \
                         it was, so any highlight mark there with annotation-id m-1 stays"
                    ),
                    "{out}"
                );
            }
        }
    }

    /// Comment 555 on page 12345 at `version`, saying `text`, as the v2 API
    /// gives it with its body.
    fn comment_555(version: u32, text: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "555", "pageId": "12345", "version": {"number": version},
            "body": {"atlas_doc_format": {
                "value": crate::test_support::paragraph_body(text).to_string()
            }}
        })
    }

    /// rust-works/jiraiya#728: a comment edited while the question waited is
    /// not deleted unseen. A new version alone, as resolving makes, is not an
    /// edit, and replies the question named are not warned of again.
    #[tokio::test]
    async fn a_comment_edited_while_asked_is_not_deleted() {
        for (kind, arg) in [
            ("footer", CommentKindArg::Footer),
            ("inline", CommentKindArg::Inline),
        ] {
            for (after, edited) in [
                (comment_555(2, "Edited."), true),
                (comment_555(2, "As asked."), false),
            ] {
                let server = wiremock::MockServer::start().await;
                let route = format!("/wiki/api/v2/{kind}-comments/555");
                crate::test_support::mount_changed_target(
                    &server,
                    &route,
                    comment_555(1, "As asked."),
                    after,
                )
                .await;
                crate::test_support::mount_delete_target(
                    &server,
                    &format!("{route}/children"),
                    serde_json::json!({"results": [{"id": "556"}]}),
                )
                .await;
                wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                    .respond_with(wiremock::ResponseTemplate::new(204))
                    .expect(u64::from(!edited))
                    .mount(&server)
                    .await;

                let (result, out) = delete_555(&server, arg, true, false, false, "y\n").await;

                if edited {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        format!(
                            "{} comment 555 on page 12345 was not deleted: its body changed \
                             while you were asked, and a deleted comment cannot be restored. \
                             Nothing was deleted: look at the comment, then run the command again",
                            crate::atlassian::delete_target::capitalised(kind)
                        )
                    );
                    assert!(out.ends_with("[y/N] "), "{out}");
                } else {
                    result.unwrap();
                    assert!(out.contains("Deleted comment 555."), "{out}");
                }
                let reads = server.received_requests().await.unwrap();
                assert!(reads
                    .iter()
                    .filter(|r| r.url.path() == route && r.method.as_str() == "GET")
                    .all(|r| r.url.query() == Some("body-format=atlas_doc_format")));
            }
        }
    }

    /// rust-works/jiraiya#728: a comment that cannot be read after the answer
    /// is not deleted, and the refusal says which read failed.
    #[tokio::test]
    async fn a_comment_not_read_again_after_the_answer_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        let route = "/wiki/api/v2/footer-comments/555";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(comment_555(1, "As asked.")),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&server)
            .await;
        crate::test_support::mount_delete_target(
            &server,
            &format!("{route}/children"),
            serde_json::json!({"results": []}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let (result, _) =
            delete_555(&server, CommentKindArg::Footer, false, false, false, "y\n").await;

        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.starts_with("Nothing was deleted: the read made again after your answer failed: "),
            "{err}"
        );
        assert!(err.contains("500"), "{err}");
    }

    /// rust-works/jiraiya#490: the dry run refuses a comment of the other
    /// kind, and one that does not exist, and deletes nothing.
    #[tokio::test]
    async fn delete_comment_dry_run_refuses_the_wrong_kind_or_a_missing_id() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "inline").await;
        let api = mock_api(&server);
        for (comment_id, wanted) in [
            (
                "555",
                "Comment 555 is an inline comment, not a footer comment, so nothing was \
                 deleted; give its kind as inline",
            ),
            (
                "999",
                "Footer comment 999 does not exist, or you cannot see it, so nothing was deleted",
            ),
        ] {
            let mut input = std::io::Cursor::new(Vec::<u8>::new());
            let mut output = Vec::<u8>::new();
            let err = DeleteCommand {
                comment_id: comment_id.to_string(),
                kind: CommentKindArg::Footer,
                orphan_replies: false,
                force: false,
                dry_run: true,
            }
            .execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), wanted);
            assert!(output.is_empty());
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_dry_run_makes_no_api_call() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "inline").await;
        let api = mock_api(&server);
        let cmd = DeleteCommand {
            comment_id: "555".to_string(),
            kind: CommentKindArg::Inline,
            orphan_replies: false,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would delete inline comment 555 on page 12345.\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_comment_rejects_an_invalid_id_before_previewing_or_prompting() {
        for (force, dry_run) in [(false, true), (false, false), (true, false)] {
            let server = wiremock::MockServer::start().await;
            let api = mock_api(&server);
            let cmd = DeleteCommand {
                comment_id: "1/2".to_string(),
                kind: CommentKindArg::Footer,
                orphan_replies: false,
                force,
                dry_run,
            };
            let mut input = std::io::Cursor::new(b"y\n".to_vec());
            let mut output = Vec::<u8>::new();
            let err = cmd
                .execute_with_io(&api, &mut input, &mut output)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Invalid comment ID"), "{err}");
            assert!(output.is_empty());
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }

    // ── CommentCommand::execute() end-to-end ───────────────────────
    //
    // Drives the top-level dispatch arm *and* each subcommand's execute()
    // wrapper (create_client + API call) against a wiremock.

    fn comment_detail_mock(segment: &str) -> wiremock::Mock {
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

    fn comment_put_mock(segment: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{segment}/555"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555"})),
            )
    }

    #[tokio::test]
    async fn comment_command_execute_edit_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        comment_detail_mock("footer-comments").mount(&server).await;
        comment_put_mock("footer-comments").mount(&server).await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body.md");
        std::fs::write(&file, "revised body\n").unwrap();

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        CommentCommand {
            command: CommentSubcommands::Edit(EditCommand {
                expected_version: None,
                comment_id: "555".to_string(),
                kind: CommentKindArg::Footer,
                file: Some(file.to_string_lossy().into_owned()),
                format: ConfluenceWriteFormat::Jfm,
                unlink_media: false,
                page_id: None,
                upload_images: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn comment_command_execute_delete_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "inline").await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // `--force` skips the prompt, so the wrapper's real stdin is not read.
        CommentCommand {
            command: CommentSubcommands::Delete(DeleteCommand {
                comment_id: "555".to_string(),
                kind: CommentKindArg::Inline,
                orphan_replies: false,
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn comment_command_execute_resolve_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        comment_detail_mock("inline-comments").mount(&server).await;
        comment_put_mock("inline-comments").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        CommentCommand {
            command: CommentSubcommands::Resolve(ResolveCommand {
                comment_id: "555".to_string(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn comment_command_execute_reopen_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        comment_detail_mock("inline-comments").mount(&server).await;
        comment_put_mock("inline-comments").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        CommentCommand {
            command: CommentSubcommands::Reopen(ReopenCommand {
                comment_id: "555".to_string(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn delete_comment_prompt_no_makes_no_delete() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "footer").await;
        let api = mock_api(&server);
        let cmd = DeleteCommand {
            comment_id: "555".to_string(),
            kind: CommentKindArg::Footer,
            orphan_replies: false,
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Delete footer comment 555 on page 12345? [y/N] Cancelled.\n"
        );
    }

    // ── run_list_comments / run_add_comment ────────────────────────

    fn mock_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        ConfluenceApi::new(client)
    }

    /// Mounts page 12345, whose body holds "the anchor", and its space.
    async fn mount_page_to_anchor_in(server: &wiremock::MockServer) {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "the anchor"}]}
        ]});
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "T",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": body.to_string()}}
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
    async fn run_list_comments_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api = mock_api(&server);
        assert!(run_list_comments(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindFilter::Footer,
            25,
            &OutputFormat::Table,
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_comments_json_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api = mock_api(&server);
        assert!(run_list_comments(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindFilter::Footer,
            25,
            &OutputFormat::Json,
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_comments_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/99999/footer-comments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let err = run_list_comments(
            &api,
            ConfluenceContentType::Page,
            "99999",
            CommentKindFilter::Footer,
            25,
            &OutputFormat::Table,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_list_comments_inline_kind_hits_inline_endpoint() {
        // `Inline` filter must NOT touch the footer endpoint.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        assert!(run_list_comments(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindFilter::Inline,
            25,
            &OutputFormat::Json,
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_comments_all_kind_fetches_both() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "f1",
                        "version": {"authorId": "alice", "createdAt": "2026-04-01T10:00:00Z"}
                    }]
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
                    "results": [{
                        "id": "i1",
                        "version": {"authorId": "bob", "createdAt": "2026-04-02T10:00:00Z"}
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = mock_api(&server);
        assert!(run_list_comments(
            &api,
            ConfluenceContentType::Page,
            "12345",
            CommentKindFilter::All,
            25,
            &OutputFormat::Json,
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_replies_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/abc/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        // An empty listing is followed by a read of the comment.
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/inline-comments/abc",
            serde_json::json!({"id": "abc"}),
        )
        .await;

        let api = mock_api(&server);
        let mut output = Vec::new();
        run_list_replies(
            &api,
            "abc",
            CommentKind::Inline,
            0,
            25,
            &OutputFormat::Table,
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "No comments.\n");
    }

    #[tokio::test]
    async fn run_add_comment_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "200"})),
            )
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let mut output = Vec::new();
        run_add_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &adf,
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added footer comment 200 to page 12345.\n"
        );
    }

    #[tokio::test]
    async fn run_add_comment_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let mut output = Vec::new();
        let err = run_add_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &adf,
            &mut output,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("403"));
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn run_add_inline_comment_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "300"})),
            )
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let anchor = InlineAnchor {
            text: "phrase".to_string(),
            match_index: 1,
            match_count: 2,
        };
        let mut output = Vec::new();
        run_add_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &adf,
            &anchor,
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added inline comment 300 to page 12345, anchored to \"phrase\" (occurrence 2 of 2).\n"
        );
    }

    // ── *Command::execute (env-mutex serialised) ───────────────────
    //
    // Each `*::execute()` is a thin wrapper around `create_client()` and a
    // `run_*` helper. Exercising the `Err` propagation through `?` plus one
    // happy-path dispatch is enough to cover the wrapper; the underlying
    // helper logic is covered by the `run_*` tests above.

    fn set_atlassian_env(uri: &str) {
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL, uri);
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN, "t");
    }

    fn clear_atlassian_env() {
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN);
    }

    #[tokio::test]
    async fn list_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = ListCommand {
            id: "12345".to_string(),
            blog: false,
            kind: CommentKindFilter::All,
            limit: 25,
            output: OutputFormat::Yaml,
            format: None,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/footer-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/inline-comments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::List(ListCommand {
                id: "12345".to_string(),
                blog: false,
                kind: CommentKindFilter::All,
                limit: 25,
                output: OutputFormat::Json,
                format: None,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn add_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let temp_dir = tempfile::tempdir().unwrap();
        let body_path = temp_dir.path().join("body.md");
        fs::write(&body_path, "Hello").unwrap();

        let cmd = AddCommand {
            id: "12345".to_string(),
            blog: false,
            file: Some(body_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            unlink_media: false,
            upload_images: false,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn add_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})),
            )
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let body_path = temp_dir.path().join("body.md");
        fs::write(&body_path, "Hello").unwrap();

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::Add(AddCommand {
                id: "12345".to_string(),
                blog: false,
                file: Some(body_path.to_str().unwrap().to_string()),
                format: ConfluenceWriteFormat::Jfm,
                unlink_media: false,
                upload_images: false,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn add_inline_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let temp_dir = tempfile::tempdir().unwrap();
        let body_path = temp_dir.path().join("body.md");
        fs::write(&body_path, "Hello").unwrap();

        let cmd = AddInlineCommand {
            id: "12345".to_string(),
            blog: false,
            file: Some(body_path.to_str().unwrap().to_string()),
            format: ContentFormat::Jfm,
            anchor_text: "phrase".to_string(),
            match_index: None,
            unlink_media: false,
            upload_images: false,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn add_inline_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"the anchor\"}]}]}"
                    }}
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
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic1"})),
            )
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let body_path = temp_dir.path().join("body.md");
        fs::write(&body_path, "Inline note").unwrap();

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::AddInline(AddInlineCommand {
                id: "12345".to_string(),
                blog: false,
                file: Some(body_path.to_str().unwrap().to_string()),
                format: ContentFormat::Jfm,
                anchor_text: "the anchor".to_string(),
                match_index: None,
                unlink_media: false,
                upload_images: false,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn add_inline_command_with_blog_anchors_to_the_blog_post() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"the anchor\"}]}]}"
                    }}
                })),
            )
            .expect(1)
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
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "blogPostId": "777",
                "inlineCommentProperties": {"textSelection": "the anchor"}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "ic1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let body_path = temp_dir.path().join("body.md");
        fs::write(&body_path, "Inline note").unwrap();

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::AddInline(AddInlineCommand {
                id: "777".to_string(),
                blog: true,
                file: Some(body_path.to_str().unwrap().to_string()),
                format: ContentFormat::Jfm,
                anchor_text: "the anchor".to_string(),
                match_index: None,
                unlink_media: false,
                upload_images: false,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn run_list_and_add_comments_on_a_blog_post() {
        let server = wiremock::MockServer::start().await;
        for kind in ["footer-comments", "inline-comments"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/blogposts/777/{kind}"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": []})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"blogPostId": "777"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "200"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        run_list_comments(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            CommentKindFilter::All,
            25,
            &OutputFormat::Json,
        )
        .await
        .unwrap();
        let mut output = Vec::new();
        run_add_comment(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            &ValidatedAdfDocument::empty(),
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added footer comment 200 to blog post 777.\n"
        );
    }

    #[tokio::test]
    async fn replies_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = RepliesCommand {
            id: "abc".to_string(),
            kind: CommentKindArg::Inline,
            max_depth: 0,
            limit: 25,
            output: OutputFormat::Yaml,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn replies_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/inline-comments/abc/children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/inline-comments/abc",
            serde_json::json!({"id": "abc"}),
        )
        .await;

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::Replies(RepliesCommand {
                id: "abc".to_string(),
                kind: CommentKindArg::Inline,
                max_depth: 0,
                limit: 25,
                output: OutputFormat::Json,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn limit_comments_treats_zero_as_unlimited_and_says_what_it_drops() {
        let comments = || {
            vec![
                sample_comment("1", "a", None),
                sample_comment("2", "b", None),
            ]
        };
        for limit in [0, 2, 3] {
            let mut kept = comments();
            assert_eq!(limit_comments(&mut kept, limit), None, "{limit}");
            assert_eq!(kept.len(), 2);
        }
        let mut kept = comments();
        assert_eq!(
            limit_comments(&mut kept, 1).as_deref(),
            Some("Showing 1 of 2 comments")
        );
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn render_comments_shows_resolution_and_edit_time() {
        let mut comment = sample_comment("7", "alice", None);
        comment.resolution_status = Some("resolved".to_string());
        comment.updated = Some("2026-04-03T09:00:00.000Z".to_string());
        let header = render_comments(&[comment]);
        assert!(
            header.starts_with(
                "--- ID 7 | alice | 2026-04-01T10:30:00 | footer | resolved | updated \
                 2026-04-03T09:00:00 ---\n"
            ),
            "{header}"
        );
    }

    // ── print_drifts ───────────────────────────────────────────────

    fn sample_drift(id: &str, status: DriftStatus) -> CommentDrift {
        CommentDrift {
            resolution_status: None,
            comment_id: id.to_string(),
            author: "alice".to_string(),
            created: "2026-04-01T10:00:00.000Z".to_string(),
            marker_ref: Some("marker-1".to_string()),
            status,
            original_selection: "original text".to_string(),
            current_anchored_text: Some("current text".to_string()),
            suggested_new_anchor: None,
            suggested_match_count: None,
        }
    }

    #[test]
    fn drifts_listing_without_comments() {
        let listing = drifts_listing(&[]);
        assert_eq!(listing.table_view(), "No inline comments.\n");
        assert_eq!(listing.plain_view(), "");
    }

    #[test]
    fn drifts_listing_shows_every_status() {
        let mut lost = sample_drift("c3", DriftStatus::MarkLost);
        lost.current_anchored_text = None;
        lost.suggested_new_anchor = Some("original text".to_string());
        lost.suggested_match_count = Some(2);
        let mut drifted = sample_drift("c4", DriftStatus::Drifted);
        // Suggestion without a count exercises the `unwrap_or(0)` fallback.
        drifted.suggested_new_anchor = Some("original text".to_string());
        let mut torn = sample_drift("c2", DriftStatus::Torn);
        torn.resolution_status = Some("open".to_string());
        let mut unanchored = sample_drift("c5", DriftStatus::Unanchored);
        unanchored.marker_ref = None;
        unanchored.current_anchored_text = None;
        let drifts = vec![
            sample_drift("c1", DriftStatus::Ok),
            torn,
            lost,
            drifted,
            unanchored,
        ];
        let listing = drifts_listing(&drifts);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",STATUS,RESOLUTION,ORIGINAL,CURRENT,SUGGESTED,MATCHES\r\n\
             c1,OK,,original text,current text,,\r\n\
             c2,TORN,open,original text,current text,,\r\n\
             c3,MARK LOST,,original text,,original text,2\r\n\
             c4,DRIFTED,,original text,current text,original text,0\r\n\
             c5,UNANCHORED,,original text,,,\r\n"
        );
        let table = listing.table_view();
        assert!(table.contains("--- c2 | TORN | open ---\n"), "{table}");
        assert!(
            table.contains("  current:   (mark not present)\n"),
            "{table}"
        );
        assert!(
            table.contains("  suggested: \"original text\" (appears 2x in the current version)\n"),
            "{table}"
        );
        assert!(
            table.contains(
                "--- c5 | UNANCHORED ---\n  original:  \"original text\"\n  \
                 current:   (anchored to no text)\n"
            ),
            "{table}"
        );
    }

    // ── audit / reanchor command execution ──────────────────────────

    /// Mounts the endpoints a reanchor (and audit) needs: the page (whose ADF
    /// contains "the anchor"), its space, one inline comment `ic1` bearing
    /// marker `aaa`, and the page-update PUT.
    async fn mount_reanchor_fixture(server: &wiremock::MockServer) {
        mount_reanchor_fixture_in(server, "pages", "12345").await;
    }

    /// [`mount_reanchor_fixture`] for content `id` in the v2 `collection`.
    async fn mount_reanchor_fixture_in(server: &wiremock::MockServer, collection: &str, id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/{collection}/{id}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "Mock",
                    "status": "current",
                    "spaceId": "98",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"the anchor\"}]}]}"
                    }}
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
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{collection}/{id}/inline-comments"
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
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{collection}/{id}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn audit_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = AuditCommand {
            id: "12345".to_string(),
            blog: false,
            output: OutputFormat::Yaml,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audit_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::Audit(AuditCommand {
                id: "12345".to_string(),
                blog: false,
                output: OutputFormat::Json,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audit_command_execute_table_output_prints_drifts() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;

        set_atlassian_env(&server.uri());
        let cmd = AuditCommand {
            id: "12345".to_string(),
            blog: false,
            output: OutputFormat::Table,
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    fn reanchor_command(force: bool, dry_run: bool) -> ReanchorCommand {
        ReanchorCommand {
            id: "12345".to_string(),
            blog: false,
            comment: "ic1".to_string(),
            anchor_text: "the anchor".to_string(),
            match_index: None,
            overwrite_editor_draft: false,
            force,
            dry_run,
        }
    }

    #[tokio::test]
    async fn reanchor_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = reanchor_command(true, false);
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reanchor_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;

        set_atlassian_env(&server.uri());
        let cmd = CommentCommand {
            command: CommentSubcommands::Reanchor(reanchor_command(true, false)),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_cancelled_makes_no_api_calls() {
        let server = wiremock::MockServer::start().await;
        let api = mock_api(&server);

        let cmd = reanchor_command(false, false);
        let mut reader = io::Cursor::new(b"n\n".to_vec());
        let mut writer: Vec<u8> = Vec::new();
        cmd.execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap();

        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Re-anchor inline comment ic1"));
        assert!(out.contains("Cancelled."));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Runs `command` as a dry run against the re-anchor fixture, returning
    /// its result, its output and the requests it made.
    async fn reanchor_dry_run(
        command: ReanchorCommand,
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;
        let api = mock_api(&server);

        let mut reader = io::Cursor::new(Vec::new());
        let mut writer: Vec<u8> = Vec::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let requests = server.received_requests().await.unwrap();
        (result, String::from_utf8(writer).unwrap(), requests)
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_dry_run_reads_and_writes_nothing() {
        // `--dry-run` wins over `--force`.
        for force in [false, true] {
            let (result, out, requests) = reanchor_dry_run(reanchor_command(force, true)).await;
            result.unwrap();
            assert_eq!(
                out,
                "Would re-anchor inline comment ic1 on page 12345 to \"the anchor\".\n  \
                 Anchored now: nothing\n  Originally highlighted: \"old\"\n"
            );
            assert!(!requests.is_empty());
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        }
    }

    /// Runs `command` against the re-anchor fixture with an editor draft that
    /// holds an unpublished paragraph, returning its result, its output and the
    /// number of updates it sent.
    async fn reanchor_over_editor_draft(command: ReanchorCommand) -> (Result<()>, String, usize) {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Mock",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let api = mock_api(&server);
        let mut reader = io::Cursor::new(Vec::new());
        let mut writer: Vec<u8> = Vec::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let puts = crate::test_support::put_bodies(&server).await.len();
        (result, String::from_utf8(writer).unwrap(), puts)
    }

    #[tokio::test]
    async fn reanchor_over_unpublished_editor_changes_is_refused_even_with_force() {
        for dry_run in [false, true] {
            let (result, out, puts) =
                reanchor_over_editor_draft(reanchor_command(true, dry_run)).await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.ends_with("To write it anyway, pass --overwrite-editor-draft"),
                "dry run {dry_run}: {error}"
            );
            assert!(out.is_empty(), "{out}");
            assert_eq!(puts, 0);
        }
    }

    #[tokio::test]
    async fn reanchor_reads_the_draft_before_asking_to_overwrite_it() {
        // Nothing is answered, so the page is not written, but the draft was
        // read to warn of it.
        let command = ReanchorCommand {
            overwrite_editor_draft: true,
            ..reanchor_command(false, false)
        };
        let (result, out, puts) = reanchor_over_editor_draft(command).await;
        assert!(
            out.starts_with("Re-anchor inline comment ic1"),
            "{out} {result:?}"
        );
        assert_eq!(puts, 0);
    }

    #[tokio::test]
    async fn reanchor_writes_once_the_overwrite_is_confirmed() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Mock",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let api = mock_api(&server);
        let command = ReanchorCommand {
            overwrite_editor_draft: true,
            ..reanchor_command(false, false)
        };
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer: Vec<u8> = Vec::new();
        command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Re-anchored inline comment ic1"), "{out}");
        assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn reanchor_overwrites_the_editor_draft_when_asked() {
        for dry_run in [false, true] {
            let command = ReanchorCommand {
                overwrite_editor_draft: true,
                ..reanchor_command(true, dry_run)
            };
            let (result, _, puts) = reanchor_over_editor_draft(command).await;
            result.unwrap();
            assert_eq!(puts, usize::from(!dry_run), "dry run {dry_run}");
        }
    }

    #[tokio::test]
    async fn a_draft_saved_while_the_reanchor_prompt_waits_is_seen() {
        // Issue #555: refused without the override, and made with it.
        for overwrite in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_reanchor_fixture(&server).await;
            let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            crate::test_support::mount_editor_draft_once(
                &server,
                "pages",
                "12345",
                "Mock",
                &crate::test_support::paragraph_body("Saved meanwhile."),
                &asked,
            )
            .await;
            let api = mock_api(&server);
            let command = ReanchorCommand {
                overwrite_editor_draft: overwrite,
                ..reanchor_command(false, false)
            };
            let mut reader = crate::test_support::Answer::reader("y\n", &asked);
            let mut writer: Vec<u8> = Vec::new();
            let result = command
                .execute_with_io(&api, &mut reader, &mut writer)
                .await;
            assert_eq!(result.is_ok(), overwrite, "{result:?}");
            if let Err(error) = result {
                assert!(
                    error
                        .to_string()
                        .starts_with("Refusing to write page 12345"),
                    "{error}"
                );
            }
            assert_eq!(
                crate::test_support::put_bodies(&server).await.len(),
                usize::from(overwrite)
            );
        }
    }

    /// A re-anchor of blog post 777.
    fn blog_reanchor_command(force: bool, dry_run: bool) -> ReanchorCommand {
        ReanchorCommand {
            id: "777".to_string(),
            blog: true,
            ..reanchor_command(force, dry_run)
        }
    }

    #[tokio::test]
    async fn reanchor_of_a_blog_post_dry_run_names_it_and_reads_only_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture_in(&server, "blogposts", "777").await;
        let api = mock_api(&server);
        let mut reader = io::Cursor::new(Vec::new());
        let mut writer: Vec<u8> = Vec::new();
        blog_reanchor_command(false, true)
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(writer).unwrap(),
            "Would re-anchor inline comment ic1 on blog post 777 to \"the anchor\".\n  \
             Anchored now: nothing\n  Originally highlighted: \"old\"\n"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        assert!(
            requests.iter().all(|r| !r.url.path().contains("/pages/")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn reanchor_of_a_blog_post_asks_by_name_and_puts_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture_in(&server, "blogposts", "777").await;
        let api = mock_api(&server);
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer: Vec<u8> = Vec::new();
        blog_reanchor_command(false, false)
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(
            out.starts_with(
                "Re-anchor inline comment ic1 on blog post 777 to \"the anchor\"? [y/N] "
            ),
            "{out}"
        );
        assert!(
            out.ends_with("Re-anchored inline comment ic1 to \"the anchor\".\n"),
            "{out}"
        );
        let requests = server.received_requests().await.unwrap();
        let puts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(puts, ["/wiki/api/v2/blogposts/777"]);
    }

    #[tokio::test]
    async fn run_audit_of_a_blog_post_reads_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture_in(&server, "blogposts", "777").await;
        let api = mock_api(&server);
        run_audit(
            &api,
            ConfluenceContentType::BlogPost,
            "777",
            &OutputFormat::Json,
        )
        .await
        .unwrap();
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert!(
            paths.contains(&"/wiki/api/v2/blogposts/777/inline-comments".to_string()),
            "{paths:?}"
        );
        assert!(paths.iter().all(|p| !p.contains("/pages/")), "{paths:?}");
    }

    #[test]
    fn audit_and_reanchor_parse_the_blog_flag() {
        let audit = AuditCommand::try_parse_from(["audit", "777", "--blog"]).unwrap();
        assert!(audit.blog);
        let reanchor = ReanchorCommand::try_parse_from([
            "reanchor",
            "777",
            "--blog",
            "--comment",
            "ic1",
            "--anchor-text",
            "x",
        ])
        .unwrap();
        assert!(reanchor.blog);
        let page = AuditCommand::try_parse_from(["audit", "12345"]).unwrap();
        assert!(!page.blog);
    }

    #[tokio::test]
    async fn reanchor_dry_run_rejects_what_the_reanchor_would_reject() {
        let unknown_comment = ReanchorCommand {
            comment: "99999999".to_string(),
            ..reanchor_command(false, true)
        };
        let missing_text = ReanchorCommand {
            anchor_text: "no such text".to_string(),
            ..reanchor_command(false, true)
        };
        let index_out_of_range = ReanchorCommand {
            match_index: Some(9),
            ..reanchor_command(false, true)
        };
        for command in [unknown_comment, missing_text, index_out_of_range] {
            let (result, out, requests) = reanchor_dry_run(command).await;
            assert!(result.is_err(), "{out}");
            assert_eq!(out, "");
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        }
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_confirmed_proceeds() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;
        let api = mock_api(&server);

        let cmd = reanchor_command(false, false);
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer: Vec<u8> = Vec::new();
        cmd.execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap();

        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Re-anchored inline comment ic1"));
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .any(|r| r.method == wiremock::http::Method::PUT));
    }

    /// A writer that fails at a chosen point (`write` or, when writes are
    /// allowed through, `flush`), for exercising IO-error propagation through
    /// `execute_with_io`.
    struct FailingWriter {
        fail_write: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::Error::other("writer failed"))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("writer failed"))
        }
    }

    /// A dry-run with a failing writer makes the guard's own `writeln` fail,
    /// covering the `?` propagation on `guard_destructive_with_io` in
    /// `DeleteCommand::execute_with_io` — the last uncovered line of #1117.
    #[tokio::test]
    async fn delete_comment_dry_run_propagates_guard_error() {
        let server = wiremock::MockServer::start().await;
        mount_comment(&server, "inline").await;
        let api = mock_api(&server);
        let cmd = DeleteCommand {
            comment_id: "555".to_string(),
            kind: CommentKindArg::Inline,
            orphan_replies: false,
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter { fail_write: true };
        let err = cmd
            .execute_with_io(&api, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("writer failed"));
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_propagates_prompt_write_error() {
        let server = wiremock::MockServer::start().await;
        let api = mock_api(&server);

        // Without --force the guard writes the prompt first; the failing
        // writer surfaces that IO error before any API call.
        let cmd = reanchor_command(false, false);
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer = FailingWriter { fail_write: true };
        assert!(cmd
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_propagates_prompt_flush_error() {
        let server = wiremock::MockServer::start().await;
        let api = mock_api(&server);

        // Writes go through but the guard's flush after the prompt fails.
        let cmd = reanchor_command(false, false);
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer = FailingWriter { fail_write: false };
        assert!(cmd
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn reanchor_execute_with_io_propagates_result_write_error() {
        let server = wiremock::MockServer::start().await;
        mount_reanchor_fixture(&server).await;
        let api = mock_api(&server);

        // With --force the guard writes nothing; the re-anchor succeeds and
        // the failure comes from writing the success message.
        let cmd = reanchor_command(true, false);
        let mut reader = io::Cursor::new(Vec::new());
        let mut writer = FailingWriter { fail_write: true };
        assert!(cmd
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .is_err());
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .any(|r| r.method == wiremock::http::Method::PUT));
    }

    // ── reply ──────────────────────────────────────────────────────

    #[test]
    fn reply_command_parses_kind_file_and_format() {
        let cmd = ReplyCommand::try_parse_from([
            "reply",
            "555",
            "note.json",
            "--kind",
            "inline",
            "--format",
            "adf",
        ])
        .unwrap();
        assert_eq!(cmd.comment_id, "555");
        assert_eq!(cmd.file.as_deref(), Some("note.json"));
        assert_eq!(cmd.kind, CommentKindArg::Inline);
        assert!(matches!(cmd.format, ConfluenceWriteFormat::Adf));
    }

    #[test]
    fn reply_command_requires_kind() {
        assert!(ReplyCommand::try_parse_from(["reply", "555"]).is_err());
    }

    fn sample_reply() -> CommentReply {
        CommentReply {
            id: Some("900".to_string()),
            kind: CommentKind::Inline,
            requested_parent_id: "555".to_string(),
            parent_id: "555".to_string(),
            thread_resolution_status: Some("open".to_string()),
            thread_status_unknown: false,
        }
    }

    #[test]
    fn describe_reply_names_the_new_comment() {
        assert_eq!(
            describe_reply(&sample_reply()),
            "Added reply 900 to inline comment 555."
        );
    }

    #[test]
    fn describe_reply_says_when_the_id_is_unknown() {
        let reply = CommentReply {
            id: None,
            requested_parent_id: "777".to_string(),
            thread_resolution_status: Some("resolved".to_string()),
            ..sample_reply()
        };
        assert_eq!(
            describe_reply(&reply),
            "Added reply to inline comment 555. Confluence did not return its ID; \
             `jiraiya confluence comment replies 555 --kind inline` shows it.\n\
             Comment 777 is a reply, so the reply joined the thread of comment 555.\n\
             The thread stays resolved; `jiraiya confluence comment reopen` on comment 555 \
             reopens it."
        );
    }

    #[test]
    fn describe_reply_says_which_thread_a_reply_to_a_reply_joined() {
        let reply = CommentReply {
            requested_parent_id: "777".to_string(),
            thread_resolution_status: None,
            ..sample_reply()
        };
        assert_eq!(
            describe_reply(&reply),
            "Added reply 900 to inline comment 555.\n\
             Comment 777 is a reply, so the reply joined the thread of comment 555."
        );
    }

    #[test]
    fn describe_reply_says_a_resolved_thread_stays_resolved() {
        let reply = CommentReply {
            thread_resolution_status: Some("resolved".to_string()),
            ..sample_reply()
        };
        assert_eq!(
            describe_reply(&reply),
            "Added reply 900 to inline comment 555.\n\
             The thread stays resolved; `jiraiya confluence comment reopen` on comment 555 \
             reopens it."
        );
    }

    #[test]
    fn describe_reply_says_when_the_thread_status_is_unknown() {
        let reply = CommentReply {
            requested_parent_id: "777".to_string(),
            thread_resolution_status: None,
            thread_status_unknown: true,
            ..sample_reply()
        };
        assert_eq!(
            describe_reply(&reply),
            "Added reply 900 to inline comment 555.\n\
             Comment 777 is a reply, so the reply joined the thread of comment 555.\n\
             Comment 555 could not be read, so whether the thread is resolved is unknown; \
             a reply leaves a resolved thread resolved, and \
             `jiraiya confluence comment reopen` on comment 555 reopens it."
        );
    }

    #[test]
    fn render_comments_names_the_comment_a_reply_answers() {
        let mut reply = sample_comment("901", "alice", None);
        reply.parent_comment_id = Some("900".to_string());
        let out = render_comments(&[reply]);
        assert!(
            out.starts_with("--- ID 901 | alice | 2026-04-01T10:30:00 | footer | reply to 900 ---"),
            "{out}"
        );
    }

    #[test]
    fn replies_command_max_depth_defaults_to_every_level() {
        let cmd = RepliesCommand::try_parse_from(["replies", "555", "--kind", "footer"]).unwrap();
        assert_eq!(cmd.max_depth, 0);
        let cmd = RepliesCommand::try_parse_from([
            "replies",
            "555",
            "--kind",
            "footer",
            "--max-depth",
            "1",
        ])
        .unwrap();
        assert_eq!(cmd.max_depth, 1);
    }

    #[tokio::test]
    async fn run_list_replies_walks_a_nested_footer_thread() {
        let server = wiremock::MockServer::start().await;
        for (parent, children) in [
            ("555", serde_json::json!([{"id": "r1"}])),
            ("r1", serde_json::json!([{"id": "r2"}])),
            ("r2", serde_json::json!([])),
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

        let api = mock_api(&server);
        let mut output = Vec::new();
        run_list_replies(
            &api,
            "555",
            CommentKind::Footer,
            0,
            0,
            &OutputFormat::Table,
            &mut output,
        )
        .await
        .unwrap();
        let headers: Vec<String> = String::from_utf8(output)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("---"))
            .map(|l| l.split(" | ").last().unwrap().to_string())
            .collect();
        assert_eq!(headers, ["reply to 555 ---", "reply to r1 ---"]);
    }

    #[tokio::test]
    async fn run_list_replies_stops_at_the_limit() {
        let server = wiremock::MockServer::start().await;
        for (parent, children, expect) in [
            ("555", serde_json::json!([{"id": "r1"}, {"id": "r2"}]), 1),
            ("r1", serde_json::json!([]), 1),
            ("r2", serde_json::json!([]), 0),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/footer-comments/{parent}/children"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": children})),
                )
                .expect(expect)
                .mount(&server)
                .await;
        }

        let api = mock_api(&server);
        let mut output = Vec::new();
        run_list_replies(
            &api,
            "555",
            CommentKind::Footer,
            0,
            1,
            &OutputFormat::Json,
            &mut output,
        )
        .await
        .unwrap();
        let listed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], "r1");
        assert_eq!(listed[0]["parent_comment_id"], "555");
    }

    #[tokio::test]
    async fn run_add_comments_report_a_failed_write() {
        let server = wiremock::MockServer::start().await;
        for path in [
            "/wiki/api/v2/footer-comments",
            "/wiki/api/v2/inline-comments",
        ] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(path))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "1"})),
                )
                .mount(&server)
                .await;
        }
        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let anchor = InlineAnchor {
            text: "phrase".to_string(),
            match_index: 0,
            match_count: 1,
        };

        let mut writer = FailingWriter { fail_write: true };
        let err = run_add_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &adf,
            &mut writer,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("writer failed"), "{err}");
        let err = run_add_inline_comment(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &adf,
            &anchor,
            &mut writer,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("writer failed"), "{err}");
    }

    #[test]
    fn replies_left_out_says_the_total_is_unknown() {
        assert_eq!(replies_left_out(25), "Showing the first 25 replies");
    }

    #[test]
    fn describe_added_comment_says_when_the_id_is_unknown() {
        assert_eq!(
            describe_added_comment(None, ConfluenceContentType::Page, "12345"),
            "Added footer comment to page 12345. Confluence did not return its ID; \
             `comment list` (MCP: `confluence_comment_list`) shows it."
        );
        let anchor = InlineAnchor {
            text: "plan".to_string(),
            match_index: 0,
            match_count: 1,
        };
        assert_eq!(
            describe_added_inline_comment(None, ConfluenceContentType::Page, "12345", &anchor),
            "Added inline comment to page 12345, anchored to \"plan\" (occurrence 1 of 1). \
             Confluence did not return its ID; `comment list` (MCP: `confluence_comment_list`) \
             shows it."
        );
    }

    #[tokio::test]
    async fn run_reply_comment_posts_reply_and_prints_new_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555", "version": {"number": 1}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"parentCommentId": "555"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": "900", "parentCommentId": "555"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let mut output = Vec::new();
        run_reply_comment(&api, "555", CommentKind::Footer, &adf, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added reply 900 to footer comment 555.\n"
        );
    }

    #[tokio::test]
    async fn run_reply_comment_succeeds_when_the_response_names_no_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "555", "version": {"number": 1}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"parentCommentId": "555"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        // The reply was posted, so a missing ID is no failure to retry.
        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let mut output = Vec::new();
        run_reply_comment(&api, "555", CommentKind::Footer, &adf, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added reply to footer comment 555. Confluence did not return its ID; \
             `jiraiya confluence comment replies 555 --kind footer` shows it.\n"
        );
    }

    #[tokio::test]
    async fn run_reply_comment_wrong_kind_writes_nothing() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/footer-comments/555",
            serde_json::json!({"id": "555"}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;

        let api = mock_api(&server);
        let adf = ValidatedAdfDocument::empty();
        let mut output = Vec::new();
        let err = run_reply_comment(&api, "555", CommentKind::Inline, &adf, &mut output)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Comment 555 is a footer comment, not an inline comment, so nothing was posted; \
             give its kind as footer"
        );
        assert!(output.is_empty());
    }

    // ── The other content type's ID ─────────────────────────────────

    #[tokio::test]
    async fn the_other_content_types_id_says_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let adf = ValidatedAdfDocument::empty();
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let hint = other_type_hint(
                "777",
                asked,
                crate::atlassian::confluence_api::BLOG_FLAG_CLI,
            );

            // Listed: the comment listings answer 400.
            for kind in [
                CommentKindFilter::All,
                CommentKindFilter::Footer,
                CommentKindFilter::Inline,
            ] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = mock_api(&server);
                let err = run_list_comments(&api, asked, "777", kind, 0, &OutputFormat::Table)
                    .await
                    .unwrap_err();
                assert_eq!(err.to_string(), hint);
                assert_other_type_probed(&server, "777", asked).await;
            }

            // Added: the new comment's container is not found.
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let api = mock_api(&server);
            let mut out = Vec::new();
            let err = run_add_comment(&api, asked, "777", &adf, &mut out)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), hint);
            assert!(out.is_empty());
            assert_other_type_probed(&server, "777", asked).await;

            // Added inline: the read that finds the anchor is not found.
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let api = mock_api(&server);
            let err = run_add_inline(&api, asked, "777", &adf, "text", None, &mut out)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), hint);
            assert!(out.is_empty());
            assert_other_type_probed(&server, "777", asked).await;
        }
    }

    #[tokio::test]
    async fn run_add_inline_anchors_the_comment_and_posts_it() {
        let server = wiremock::MockServer::start().await;
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"a phrase and a phrase"}]}]}"#;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "T",
                    "status": "current",
                    "spaceId": "98765",
                    "body": {"atlas_doc_format": {"value": adf}}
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
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "300"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut output = Vec::new();
        run_add_inline(
            &mock_api(&server),
            ConfluenceContentType::Page,
            "12345",
            &ValidatedAdfDocument::empty(),
            "phrase",
            Some(2),
            &mut output,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Added inline comment 300 to page 12345, anchored to \"phrase\" (occurrence 2 of 2).\n"
        );
    }

    #[tokio::test]
    async fn audit_and_reanchor_of_the_other_content_types_id_say_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            let hint = other_type_hint(
                "777",
                asked,
                crate::atlassian::confluence_api::BLOG_FLAG_CLI,
            );

            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let err = run_audit(&mock_api(&server), asked, "777", &OutputFormat::Table)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), hint);
            assert_other_type_probed(&server, "777", asked).await;

            // A dry run, and a forced re-anchor.
            for (force, dry_run) in [(false, true), (true, false)] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let mut cmd = reanchor_command(force, dry_run);
                cmd.id = "777".to_string();
                cmd.blog = blog;
                let mut reader = io::Cursor::new(Vec::new());
                let mut writer = Vec::new();
                let err = cmd
                    .execute_with_io(&mock_api(&server), &mut reader, &mut writer)
                    .await
                    .unwrap_err();
                assert_eq!(err.to_string(), hint);
                assert!(writer.is_empty());
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    /// A rendered read is refused in either format, and the refusal says what
    /// it is rather than that it is not JSON (rust-works/jiraiya#448).
    #[test]
    fn a_rendered_read_is_not_a_comment() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rendered.md");
        std::fs::write(
            &file,
            "---\ntype: confluence-rendered\nread_only: true\n---\n\ntext\n",
        )
        .unwrap();

        for format in [ContentFormat::Jfm, ContentFormat::Adf] {
            let error = parse_as_add(file.to_str(), format).unwrap_err();
            assert!(
                error.to_string().contains("rendered, read-only view"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn a_limited_listing_prints_its_comments_and_the_note() {
        let comments = vec![
            sample_comment("1", "A", None),
            sample_comment("2", "B", None),
        ];
        print_limited_comments(comments, 1, &OutputFormat::Table).unwrap();
    }

    // ── media Confluence cannot find (rust-works/jiraiya#580) ──────

    /// A comment body holding an inline file and an image whose attachments
    /// are in the trash, as JFM and as ADF read raw.
    const UNKNOWN_MEDIA_BODIES: [(ContentFormat, &str); 2] = [
        (
            ContentFormat::Jfm,
            "See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} here.\n\n\
             ![](){type=file id=UNKNOWN_MEDIA_ID collection=}\n",
        ),
        (
            ContentFormat::Adf,
            r#"{"version":1,"type":"doc","content":[
                {"type":"mediaGroup","content":[{"type":"media","attrs":{"type":"file",
                    "id":"UNKNOWN_MEDIA_ID","collection":"","__fileName":"note.txt"}}]},
                {"type":"mediaSingle","attrs":{"layout":"center"},"content":[{"type":"media",
                    "attrs":{"type":"file","id":"UNKNOWN_MEDIA_ID","collection":""}}]}]}"#,
        ),
    ];

    /// The `--format` of the commands that also take storage format.
    fn write_format(format: &ContentFormat) -> ConfluenceWriteFormat {
        match format {
            ContentFormat::Jfm => ConfluenceWriteFormat::Jfm,
            ContentFormat::Adf => ConfluenceWriteFormat::Adf,
        }
    }

    /// The four commands that send a comment body, reading it from `file`,
    /// each with how its refusal starts.
    fn comment_body_commands(
        file: &std::path::Path,
        format: &ContentFormat,
        unlink_media: bool,
    ) -> [(CommentSubcommands, &'static str); 4] {
        let file = Some(file.to_str().unwrap().to_string());
        [
            (
                CommentSubcommands::Add(AddCommand {
                    id: "12345".to_string(),
                    blog: false,
                    file: file.clone(),
                    format: write_format(format),
                    unlink_media,
                    upload_images: false,
                }),
                "Refusing to comment on page 12345: the comment's body holds 2 media",
            ),
            (
                CommentSubcommands::AddInline(AddInlineCommand {
                    id: "12345".to_string(),
                    blog: false,
                    file: file.clone(),
                    format: format.clone(),
                    anchor_text: "the anchor".to_string(),
                    match_index: None,
                    unlink_media,
                    upload_images: false,
                }),
                "Refusing to comment on page 12345: the comment's body holds 2 media",
            ),
            (
                CommentSubcommands::Reply(ReplyCommand {
                    comment_id: "555".to_string(),
                    file: file.clone(),
                    kind: CommentKindArg::Footer,
                    format: write_format(format),
                    unlink_media,
                    page_id: None,
                    upload_images: false,
                }),
                "Refusing to reply to footer comment 555: the reply's body holds 2 media",
            ),
            (
                CommentSubcommands::Edit(EditCommand {
                    comment_id: "555".to_string(),
                    kind: CommentKindArg::Footer,
                    file,
                    format: write_format(format),
                    expected_version: None,
                    unlink_media,
                    page_id: None,
                    upload_images: false,
                }),
                "Refusing to edit footer comment 555: the new body holds 2 media",
            ),
        ]
    }

    #[tokio::test]
    async fn comment_commands_refuse_media_confluence_cannot_find_before_any_request() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body");

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for (format, body) in UNKNOWN_MEDIA_BODIES {
            fs::write(&file, body).unwrap();
            for (command, start) in comment_body_commands(&file, &format, false) {
                let error = CommentCommand { command }
                    .execute()
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(error.starts_with(start), "{error}");
                assert!(
                    error.ends_with("To unlink them anyway, pass --unlink-media"),
                    "{error}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unlink_media_sends_each_comment_with_a_warning() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_page_to_anchor_in(&server).await;
        comment_detail_mock("footer-comments").mount(&server).await;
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
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body");

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for (format, body) in UNKNOWN_MEDIA_BODIES {
            fs::write(&file, body).unwrap();
            for (command, start) in comment_body_commands(&file, &format, true) {
                let (result, warnings) = Box::pin(crate::atlassian::warnings::collect(
                    CommentCommand { command }.execute(),
                ))
                .await;
                result.unwrap();
                // The JFM body's inline file is also moved (issue #724).
                let moved = matches!(format, ContentFormat::Jfm);
                assert_eq!(
                    warnings.len(),
                    1 + usize::from(moved),
                    "{start}: {warnings:?}"
                );
                assert!(
                    warnings[warnings.len() - 1].contains("`UNKNOWN_ATTACHMENT`"),
                    "{warnings:?}"
                );
            }
        }

        let sent: Vec<(String, String)> = server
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
        let each = [
            "POST /wiki/api/v2/footer-comments",
            "POST /wiki/api/v2/inline-comments",
            "POST /wiki/api/v2/footer-comments",
            "PUT /wiki/api/v2/footer-comments/555",
        ];
        assert_eq!(requests, [each, each].concat());
        for (request, adf) in &sent {
            assert_eq!(
                adf.matches("UNKNOWN_MEDIA_ID").count(),
                2,
                "{request}: {adf}"
            );
        }
    }

    /// Issue rust-works/jiraiya#633: `add`, `add-inline`, `reply` and `edit`
    /// refuse a blank body, naming its file, before any request.
    #[tokio::test]
    async fn comment_commands_refuse_a_blank_body_before_any_request() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body");

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for (format, body) in [
            (ContentFormat::Jfm, ""),
            (ContentFormat::Jfm, "  \n\n\t\n"),
            (ContentFormat::Jfm, "---\ntype: confluence\n---\n"),
            (
                ContentFormat::Adf,
                r#"{"version":1,"type":"doc","content":[]}"#,
            ),
            (
                ContentFormat::Adf,
                r#"{"version":1,"type":"doc","content":[{"type":"paragraph"}]}"#,
            ),
        ] {
            fs::write(&file, body).unwrap();
            for (command, _) in comment_body_commands(&file, &format, false) {
                let error = CommentCommand { command }
                    .execute()
                    .await
                    .unwrap_err()
                    .to_string();
                assert_eq!(
                    error,
                    format!(
                        "The comment body from file {} is blank: it holds no text or other \
                         content, so nothing was sent",
                        file.display()
                    ),
                    "{body:?}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── --upload-images checks before uploading (issue #891) ────────

    use crate::test_support::image_upload;

    /// The writes `confluence comment <args>` of `content` with
    /// `--upload-images` made, and its result.
    #[allow(clippy::future_not_send)]
    async fn comment_uploading(args: &[&str], content: &str) -> (Result<()>, Vec<String>) {
        let server = image_upload::confluence().await;
        let (_dir, file) = image_upload::body_file(content);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let args = std::iter::once("comment")
            .chain(args.iter().copied())
            .chain([file.as_str(), "--upload-images"]);
        let result = CommentCommand::try_parse_from(args)
            .unwrap()
            .execute()
            .await;
        (result, image_upload::writes(&server).await)
    }

    #[tokio::test]
    async fn a_comment_that_is_refused_uploads_nothing() {
        let invalid = format!("![s](shot.png)\n\n{}\n", image_upload::INVALID_BODY);
        let good = "![s](shot.png)\n";
        let cases: [(&[&str], &str); 10] = [
            // A body that fails validation.
            (&["add", "12345"], &invalid),
            (
                &["edit", "555", "--kind", "footer", "--page-id", "12345"],
                &invalid,
            ),
            // A page that is not there as a blog post.
            (&["add", "12345", "--blog"], good),
            // An anchor that is not on the page.
            (&["add-inline", "12345", "--anchor-text", "missing"], good),
            (
                &[
                    "add-inline",
                    "12345",
                    "--anchor-text",
                    "anchor",
                    "--match-index",
                    "9",
                ],
                good,
            ),
            // A comment that has changed, and one that is not there.
            (
                &[
                    "edit",
                    "555",
                    "--kind",
                    "footer",
                    "--page-id",
                    "12345",
                    "--expected-version",
                    "1",
                ],
                good,
            ),
            (
                &["edit", "999", "--kind", "footer", "--page-id", "12345"],
                good,
            ),
            // A reply that fails validation, one to a comment that is not
            // there, and one to a comment of the other kind.
            (
                &["reply", "555", "--kind", "footer", "--page-id", "12345"],
                &invalid,
            ),
            (
                &["reply", "999", "--kind", "footer", "--page-id", "12345"],
                good,
            ),
            (
                &["reply", "555", "--kind", "inline", "--page-id", "12345"],
                good,
            ),
        ];
        for (args, content) in cases {
            let (result, writes) = comment_uploading(args, content).await;
            assert!(result.is_err(), "{args:?}");
            assert!(writes.is_empty(), "{args:?}: {writes:?}");
        }
    }

    /// Issue rust-works/jiraiya#890: a reply embeds an `attachment:` reference
    /// and a local image.
    #[tokio::test]
    async fn a_reply_embeds_an_attachment_and_a_local_image() {
        use image_upload::{MEDIA_ID, OLD_MEDIA_ID};
        let server = image_upload::confluence().await;
        image_upload::attach_old_png(&server, "pages", "12345").await;
        let (_dir, file) = image_upload::body_file("![o](attachment:old.png)\n\n![s](shot.png)\n");
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let args = [
            "comment",
            "reply",
            "555",
            "--kind",
            "footer",
            "--page-id",
            "12345",
            file.as_str(),
            "--upload-images",
        ];
        CommentCommand::try_parse_from(args)
            .unwrap()
            .execute()
            .await
            .unwrap();

        assert_eq!(
            image_upload::writes(&server).await,
            [
                "POST /wiki/rest/api/content/12345/child/attachment",
                "POST /wiki/api/v2/footer-comments",
            ]
        );
        let adf = image_upload::sent_adf(&server, "POST /wiki/api/v2/footer-comments").await;
        for expected in [OLD_MEDIA_ID, MEDIA_ID, "contentId-12345"] {
            assert!(adf.contains(expected), "{expected}: {adf}");
        }
    }

    /// An inline reply uploads and embeds as a footer reply does.
    #[tokio::test]
    async fn an_inline_reply_embeds_a_local_image() {
        let server = image_upload::confluence().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/inline-comments/555"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "555", "pageId": "12345", "version": {"number": 1}
                })),
            )
            .mount(&server)
            .await;
        let (_dir, file) = image_upload::body_file("![s](shot.png)\n");
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let args = [
            "comment",
            "reply",
            "555",
            "--kind",
            "inline",
            "--page-id",
            "12345",
            file.as_str(),
            "--upload-images",
        ];
        CommentCommand::try_parse_from(args)
            .unwrap()
            .execute()
            .await
            .unwrap();

        assert_eq!(
            image_upload::writes(&server).await,
            [
                "POST /wiki/rest/api/content/12345/child/attachment",
                "POST /wiki/api/v2/inline-comments",
            ]
        );
        let adf = image_upload::sent_adf(&server, "POST /wiki/api/v2/inline-comments").await;
        assert!(adf.contains(image_upload::MEDIA_ID), "{adf}");
    }

    /// The upload note of a new comment on a blog post names it as one.
    #[tokio::test]
    async fn a_blog_post_comments_upload_names_the_blog_post() {
        for args in [
            &["add", "777", "--blog"][..],
            &["add-inline", "777", "--blog", "--anchor-text", "old"],
        ] {
            let server = image_upload::confluence().await;
            image_upload::add_blog_post(&server).await;
            let (_dir, file) = image_upload::body_file("![s](shot.png)\n");
            let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
                &server.uri(),
                "u@t.com",
                "tok",
            );
            let args = std::iter::once("comment")
                .chain(args.iter().copied())
                .chain([file.as_str(), "--upload-images"]);
            let command = CommentCommand::try_parse_from(args).unwrap();
            let (result, _, notes) = Box::pin(crate::atlassian::warnings::collect_with_notes(
                command.execute(),
            ))
            .await;
            result.unwrap();
            assert_eq!(
                notes,
                ["Uploaded 1 image(s) to blog post 777: shot.png (id att1)"]
            );
        }
    }

    #[tokio::test]
    async fn a_reply_with_images_and_no_page_id_sends_nothing() {
        for content in ["![o](attachment:old.png)\n", "![s](shot.png)\n"] {
            let (result, writes) =
                comment_uploading(&["reply", "555", "--kind", "footer"], content).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains("needs `--page-id`"), "{error}");
            assert!(writes.is_empty(), "{writes:?}");
        }
    }

    #[tokio::test]
    async fn a_comment_that_is_accepted_uploads_then_writes() {
        let cases: [(&[&str], &str); 4] = [
            (&["add", "12345"], "POST /wiki/api/v2/footer-comments"),
            (
                &["reply", "555", "--kind", "footer", "--page-id", "12345"],
                "POST /wiki/api/v2/footer-comments",
            ),
            (
                &["add-inline", "12345", "--anchor-text", "anchor"],
                "POST /wiki/api/v2/inline-comments",
            ),
            (
                &[
                    "edit",
                    "555",
                    "--kind",
                    "footer",
                    "--page-id",
                    "12345",
                    "--expected-version",
                    "2",
                ],
                "PUT /wiki/api/v2/footer-comments/555",
            ),
        ];
        for (args, write) in cases {
            let (result, writes) = comment_uploading(args, "![s](shot.png)\n").await;
            result.unwrap();
            assert_eq!(
                writes,
                ["POST /wiki/rest/api/content/12345/child/attachment", write],
                "{args:?}"
            );
        }
    }

    /// Runs `comment reply` or `comment edit` of comment `900`, at version 2
    /// with `on` saying what it is on, taking images from `--page-id page_id`.
    /// Page `12345` and blog post `777` each have an attachment `old.png`.
    /// Returns the result, the requests sent and the server.
    #[allow(clippy::future_not_send)]
    async fn embedding_in_comment(
        verb: &str,
        kind: &str,
        on: serde_json::Value,
        page_id: &str,
        content: &str,
    ) -> (Result<()>, Vec<String>, wiremock::MockServer) {
        let server = image_upload::confluence().await;
        image_upload::add_blog_post(&server).await;
        image_upload::attach_old_png(&server, "pages", "12345").await;
        image_upload::attach_old_png(&server, "blogposts", "777").await;
        let segment = format!("{kind}-comments");
        image_upload::add_comment(&server, &segment, "900", on).await;
        let (_dir, file) = image_upload::body_file(content);
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let args = [
            "comment",
            verb,
            "900",
            "--kind",
            kind,
            "--page-id",
            page_id,
            file.as_str(),
            "--upload-images",
        ];
        let result = CommentCommand::try_parse_from(args)
            .unwrap()
            .execute()
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        (result, sent, server)
    }

    /// The writes among the requests `sent`.
    fn writes_of(sent: &[String]) -> Vec<&str> {
        sent.iter()
            .map(String::as_str)
            .filter(|r| !r.starts_with("GET "))
            .collect()
    }

    /// Issue rust-works/jiraiya#912, for an `attachment:` reference, which
    /// uploads nothing, as for a local image.
    #[tokio::test]
    async fn a_reply_or_edit_embeds_only_from_the_comments_page() {
        let on_page = serde_json::json!({"pageId": "12345"});
        let replying = serde_json::json!({"pageId": "12345", "parentCommentId": "899"});
        for kind in ["footer", "inline"] {
            for on in [&on_page, &replying] {
                for verb in ["reply", "edit"] {
                    for content in ["![o](attachment:old.png)\n", "![s](shot.png)\n"] {
                        let case = format!("{verb} {kind} {on} {content}");

                        let (result, sent, _server) =
                            embedding_in_comment(verb, kind, on.clone(), "999", content).await;
                        assert_eq!(
                            result.unwrap_err().to_string(),
                            "Comment 900 is on page 12345, not 999: to embed images in it, give \
                             12345 as the page ID. Nothing was sent",
                            "{case}"
                        );
                        assert_eq!(
                            sent,
                            [format!("GET /wiki/api/v2/{kind}-comments/900")],
                            "{case}"
                        );

                        let (result, sent, _server) =
                            embedding_in_comment(verb, kind, on.clone(), "12345", content).await;
                        result.unwrap();
                        let write = if verb == "reply" {
                            format!("POST /wiki/api/v2/{kind}-comments")
                        } else {
                            format!("PUT /wiki/api/v2/{kind}-comments/900")
                        };
                        let mut expected = vec![write.as_str()];
                        if content.contains("shot") {
                            expected
                                .insert(0, "POST /wiki/rest/api/content/12345/child/attachment");
                        }
                        assert_eq!(writes_of(&sent), expected, "{case}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_reply_to_a_blog_post_comment_embeds_from_the_blog_post() {
        let on = serde_json::json!({"blogPostId": "777"});
        let content = "![o](attachment:old.png)\n";

        let (result, sent, _server) =
            embedding_in_comment("reply", "footer", on.clone(), "12345", content).await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Comment 900 is on blog post 777, not 12345:"),
            "{error}"
        );
        assert!(writes_of(&sent).is_empty(), "{sent:?}");

        let (result, _, server) = embedding_in_comment("reply", "footer", on, "777", content).await;
        result.unwrap();
        let adf = image_upload::sent_adf(&server, "POST /wiki/api/v2/footer-comments").await;
        assert!(adf.contains("contentId-777"), "{adf}");
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[test]
    fn a_comment_with_an_attachment_image_is_refused() {
        let adf = crate::test_support::broken_image_body().to_string();
        for (format, text) in [
            (ContentFormat::Jfm, "![a](attachment:a.png)\n"),
            (ContentFormat::Adf, adf.as_str()),
        ] {
            let input = CommentInput {
                file: None,
                format,
                write: CommentWrite::Add(ConfluenceContentType::Page, "12345"),
                unlink_media: false,
            };
            let err = parse_comment_text(text, input).unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        }
    }

    #[tokio::test]
    async fn a_comment_edit_keeps_the_attachment_image_the_comment_holds() {
        let stored = crate::test_support::broken_image_body();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "100", "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": stored.to_string()}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/wiki/api/v2/footer-comments/100"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("comment.json");
        std::fs::write(&file, stored.to_string()).unwrap();
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        EditCommand {
            comment_id: "100".to_string(),
            file: Some(file.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            kind: CommentKindArg::Footer,
            expected_version: None,
            unlink_media: false,
            page_id: None,
            upload_images: false,
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(crate::test_support::put_bodies(&server).await.len(), 1);
    }
}
