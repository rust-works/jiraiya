//! CLI commands for Confluence blog posts.
//!
//! A blog post is read and written like a page, from the blogposts
//! collection, so `read`, `edit`, `write`, `create`, `delete`, `publish` and
//! `restore` run the page commands' code for
//! [`ConfluenceContentType::BlogPost`]. They have their own
//! argument structs so that their help speaks of blog posts and offers no
//! page-only flags.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{BlogPostSummaryPage, ConfluenceContentType};
use crate::atlassian::confluence_write::check_version_message;
use crate::cli::atlassian::format::{
    print_listing, Cell, ConfluenceWriteFormat, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{
    create_client, run_edit, UPLOAD_IMAGES_EDIT_HELP, UPLOAD_IMAGES_HELP,
};

use super::create::CreateCommand;
use super::delete::DeleteCommand;
use super::patch::PatchCommand;
use super::publish::PublishCommand;
use super::read::{
    run_read_content, run_read_rendered_content, run_read_section_content,
    run_read_storage_content, section_for_confluence_read, ConfluenceReadFormat,
};
use super::restore::RestoreCommand;
use super::write::WriteCommand;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::section::SectionArgs;
use crate::cli::atlassian::web::{self, WebArgs};

/// Confluence blog post operations.
#[derive(Parser)]
pub struct BlogCommand {
    /// The blog subcommand to execute.
    #[command(subcommand)]
    pub command: BlogSubcommands,
}

/// Blog subcommands.
#[derive(Subcommand)]
pub enum BlogSubcommands {
    /// Lists blog posts in a space or across the site (mirrors the `confluence_blog_list` MCP tool).
    List(ListCommand),
    /// Fetches a blog post and outputs it as JFM markdown, ADF JSON, storage format or, with `--rendered`, as it shows (mirrors the `confluence_blog_read` MCP tool).
    ///
    /// The JFM frontmatter says `content_type: blogpost`, so that the document
    /// cannot be written to a page by mistake. Preserve the `annotation-id`
    /// spans and `localId` attributes when editing: the spans anchor inline
    /// comments.
    ///
    /// `--format storage` outputs the raw Confluence XHTML storage body
    /// (read-only: no command writes it back).
    ///
    /// Any author/version metadata is returned as Atlassian account IDs — resolve
    /// them to display names with `jiraiya confluence user get`.
    ///
    /// `--section` outputs only the section under one heading, which
    /// `confluence blog patch --section` takes back and `confluence blog write`
    /// refuses.
    Read(ReadCommand),
    /// Interactive fetch-edit-push cycle for a blog post.
    ///
    /// Opens the blog post's document in `$EDITOR` and writes it back as `blog
    /// write` would, after asking.
    Edit(EditBlogCommand),
    /// Pushes content to a blog post (mirrors the `confluence_blog_write` MCP tool).
    ///
    /// This fully replaces the body.
    ///
    /// With a JFM document, the body and title are written. The document is also
    /// compared with the blog post: one that describes a page, another blog post
    /// or another site is refused, as is a changed `space_key` or `status`, or a
    /// `version` the blog post has moved on from. A draft stays a draft, and a
    /// trashed blog post is not written.
    ///
    /// Keep the `annotation-id` spans that `blog read` emits: a body that drops
    /// the span of an open inline comment would detach the comment from the
    /// text, so it is refused (dry run included) unless `--detach-comments` is
    /// given; `--force` does not skip this check. A comment made after the
    /// document was read keeps its highlight when the text it is on and around
    /// has not changed.
    ///
    /// A document with the blog post's own title and body is not written, since
    /// there is nothing to change, unless `--allow-unchanged` or `--message` is
    /// given.
    ///
    /// Confluence overwrites the blog post's draft in its editor with what is
    /// written, so a write to a published blog post whose draft differs from it,
    /// and may hold unpublished changes, is refused (dry run included) unless
    /// `--overwrite-editor-draft` is given; `--force` does not skip this check.
    Write(WriteBlogCommand),
    /// Edits one section of a blog post in place (mirrors the `confluence_blog_patch` MCP tool).
    ///
    /// Replaces the body of the section under a heading (`--section`), appends
    /// to it (`--append`), or replaces text (`--find`/`--replace`), leaving the
    /// rest of the blog post identical in ADF, inline-comment highlights and
    /// macros included. `--dry-run` shows the change as a diff. The edit is
    /// written on condition that nobody changed the blog post since it was read;
    /// `--version` also refuses one that is no longer at the version you read.
    ///
    /// An edit that drops the highlight of an open inline comment is refused (dry
    /// run included) unless `--detach-comments` is given; `--force` does not skip
    /// this check. An edit of a published blog post whose draft in the
    /// Confluence editor differs from it, and may hold unpublished changes, is
    /// refused the same way unless `--overwrite-editor-draft` is given.
    Patch(PatchBlogCommand),
    /// Creates a new blog post (mirrors the `confluence_blog_create` MCP tool).
    ///
    /// The blog post is published, unless the document's frontmatter says
    /// `status: draft`. A page's document (one with a `page_id` and no
    /// `content_type: blogpost`) is refused, and so is one with a `parent_id`, as
    /// a blog post has no parent page. A body holding media whose attachment
    /// Confluence cannot find is refused (dry run included) unless
    /// `--unlink-media` is given. A published blog post's title is looked up
    /// among the blog posts of the day, dry runs included; when that day cannot
    /// be told, it is not, with a warning.
    Create(CreateBlogCommand),
    /// Deletes a blog post (mirrors the `confluence_blog_delete` MCP tool).
    Delete(DeleteBlogCommand),
    /// Publishes a draft blog post that has never been published (mirrors the `confluence_blog_publish` MCP tool).
    ///
    /// Its title and body become version 1. A published blog post is
    /// refused: the API cannot publish its unpublished changes. Publish them
    /// in the Confluence editor after checking them there, as a change made
    /// through the API can leave the editor's draft out of date. So is a draft
    /// whose title another blog post of the space published on the same date
    /// holds: the date it would be published on, today in the site's time
    /// zone. When that date cannot be told, the title is not checked, with a
    /// warning.
    Publish(PublishBlogCommand),
    /// Restores a blog post from the trash, or restores an earlier version (mirrors the `confluence_blog_restore` MCP tool).
    ///
    /// Without `--version`, a trashed blog post returns as it was, at its old
    /// version. One whose title another blog post of the space published on
    /// the same date has taken since is refused: rename that blog post first,
    /// or move it to the trash. With `--version`, Confluence makes a new
    /// version holding that version's body, keeping the current title unless
    /// `--restore-title` is given. A version whose body lacks the highlight of
    /// an open inline comment would detach the comment from the text, so it is
    /// refused (dry run included) unless `--detach-comments` is given;
    /// `--force` does not skip this check. A `--version` restore of a blog post
    /// whose draft in the Confluence editor differs from it is refused the same
    /// way unless `--overwrite-editor-draft` is given.
    Restore(RestoreBlogCommand),
}

impl BlogCommand {
    /// Executes the blog command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            BlogSubcommands::List(cmd) => cmd.execute().await,
            BlogSubcommands::Read(cmd) => cmd.execute().await,
            BlogSubcommands::Edit(cmd) => cmd.execute().await,
            BlogSubcommands::Write(cmd) => {
                WriteCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
            BlogSubcommands::Patch(cmd) => {
                PatchCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
            BlogSubcommands::Create(cmd) => {
                CreateCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
            BlogSubcommands::Delete(cmd) => {
                DeleteCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
            BlogSubcommands::Publish(cmd) => {
                PublishCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
            BlogSubcommands::Restore(cmd) => {
                RestoreCommand::from(cmd)
                    .execute_as(ConfluenceContentType::BlogPost)
                    .await
            }
        }
    }
}

/// Lists blog posts in a space, or in every space.
#[derive(Parser)]
pub struct ListCommand {
    /// Space key whose blog posts to list (e.g. `ENG`). Lists every space's
    /// when omitted. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Filter by status: `current`, `trashed` or `deleted` (on Server/Data
    /// Center, `current` or `trashed`). Several are separated by commas.
    /// Confluence cannot list drafts.
    #[arg(long)]
    pub status: Option<String>,

    /// Sort order. Common values: `id`, `-id`, `title`, `-title`,
    /// `created-date`, `-created-date`, `modified-date`, `-modified-date`.
    /// Passed through to the Confluence Cloud API verbatim. Confluence
    /// Server/Data Center cannot sort, and refuse it.
    // `allow_hyphen_values` keeps clap from misreading descending values like
    // `-created-date` as a short flag.
    #[arg(long, allow_hyphen_values = true)]
    pub sort: Option<String>,

    /// Pagination cursor (returned as `next_cursor` from a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of blog posts to return per response (1-250), 0 for
    /// every one.
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Executes the list command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&ConfluenceApi::new(client), &self).await
    }
}

/// Lists one response of blog posts and displays it.
async fn run_list(api: &ConfluenceApi, cmd: &ListCommand) -> Result<()> {
    let posts = api
        .list_blog_posts_by_key(
            cmd.space.as_deref(),
            cmd.status.as_deref(),
            cmd.sort.as_deref(),
            cmd.cursor.as_deref(),
            cmd.limit,
        )
        .await?;
    print_listing(&posts, &cmd.output, || posts_listing(&posts))
}

/// Blog post summaries as a listing.
fn posts_listing(posts: &BlogPostSummaryPage) -> Listing {
    let columns = ["ID", "STATUS", "SPACE", "CREATED", "TITLE"];
    let rows = posts.results.iter().map(|post| {
        vec![
            Cell::new(&post.id),
            Cell::new(&post.status),
            Cell::optional(post.space_key.as_deref().or(post.space_id.as_deref())),
            Cell::optional(post.created_at.as_deref()),
            Cell::new(&post.title),
        ]
    });
    let next = posts.next_cursor.as_ref();
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No blog posts found.")
        .maybe_note(next.map(|cursor| format!("Next page: --cursor {cursor}")))
}

/// Fetches a blog post and outputs it as JFM markdown, ADF JSON, storage
/// format or, with `--rendered`, as it shows.
#[derive(Parser)]
pub struct ReadCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH", conflicts_with_all = ["web", "print"])]
    pub out_file: Option<String>,

    /// Output format: `jfm` (markdown with frontmatter), `adf` (raw ADF JSON)
    /// or `storage` (Confluence XHTML storage format, read-only: no command
    /// writes it back).
    #[arg(long, value_enum, default_value_t = ConfluenceReadFormat::Jfm, conflicts_with_all = ["web", "print"])]
    pub format: ConfluenceReadFormat,

    /// Read a specific historical version instead of the current head
    /// (e.g. `--version 3`). Confluence stores each version as an immutable
    /// snapshot; omit for the latest. `confluence history --blog` lists them.
    #[arg(long, conflicts_with_all = ["web", "print"])]
    pub version: Option<u32>,

    /// `--web` and `--print`: opens the blog post instead.
    #[command(flatten)]
    pub web: WebArgs,

    /// `--section`, `--level` and `--occurrence`: reads one section.
    #[command(flatten)]
    pub section: SectionArgs,

    /// Output the blog post as it shows, with its macros (includes, excerpts,
    /// the table of contents, Jira issues and so on) expanded by Confluence,
    /// as readable markdown. The summary and status of single Jira issues and
    /// the pages of page trees, which Confluence leaves to the browser, are
    /// looked up and added. The output is read-only: no command writes it
    /// back.
    #[arg(long, conflicts_with_all = ["format", "section", "web", "print"])]
    pub rendered: bool,
}

impl ReadCommand {
    /// Fetches the blog post and outputs it.
    pub async fn execute(self) -> Result<()> {
        // Refused before any credential is needed.
        section_for_confluence_read(&self.section, self.format)?;
        let (client, instance_url) = create_client()?;
        if self.web.web {
            let url = web::content_url(&instance_url, client.auth_mode(), &self.id)?;
            return web::open_url(&url, self.web.print);
        }
        run_read_blog_post(&ConfluenceApi::new(client), &self, &instance_url).await
    }
}

/// Fetches the blog post `cmd` names, at its version if it names one, and
/// outputs it.
async fn run_read_blog_post(
    api: &ConfluenceApi,
    cmd: &ReadCommand,
    instance_url: &str,
) -> Result<()> {
    if let Some(selector) = section_for_confluence_read(&cmd.section, cmd.format)? {
        return run_read_section_content(
            api,
            ConfluenceContentType::BlogPost,
            &cmd.id,
            cmd.version,
            &selector,
            cmd.out_file.as_deref(),
            instance_url,
        )
        .await;
    }
    if cmd.rendered {
        return run_read_rendered_content(
            api,
            ConfluenceContentType::BlogPost,
            &cmd.id,
            cmd.version,
            cmd.out_file.as_deref(),
            instance_url,
        )
        .await;
    }
    match cmd.format.content_format() {
        Some(format) => {
            run_read_content(
                api,
                ConfluenceContentType::BlogPost,
                &cmd.id,
                cmd.version,
                cmd.out_file.as_deref(),
                &format,
                instance_url,
            )
            .await
        }
        None => {
            run_read_storage_content(
                api,
                ConfluenceContentType::BlogPost,
                &cmd.id,
                cmd.version,
                cmd.out_file.as_deref(),
            )
            .await
        }
    }
}

/// Interactive fetch-edit-push cycle for a Confluence blog post.
#[derive(Parser)]
pub struct EditBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// A message to store with the new version, which `confluence history
    /// --blog` shows. Nothing is sent, the message included, when the edit
    /// changes neither the title nor the body. A draft keeps no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    #[arg(long, help = UPLOAD_IMAGES_EDIT_HELP)]
    pub upload_images: bool,
}

impl EditBlogCommand {
    /// Fetches the blog post, opens it in the editor, and pushes changes.
    pub async fn execute(self) -> Result<()> {
        check_version_message(self.message.as_deref())?;
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_edit(
            &api,
            ConfluenceContentType::BlogPost,
            &self.id,
            self.message,
            &instance_url,
            self.upload_images,
        )
        .await
    }
}

/// Pushes content to a blog post.
#[derive(Parser)]
pub struct WriteBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body, to
    /// Confluence Server or Data Center: no frontmatter is read, the title
    /// stays, and --expected-version or --ignore-version is required.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// With `--format storage`, the version the new body was written from (a
    /// read reports it). The write is refused if the blog post has changed
    /// since.
    #[arg(long, value_name = "VERSION", conflicts_with = "ignore_version")]
    pub expected_version: Option<u32>,

    /// Writes a document that describes a page, another blog post or another
    /// site, applying only its title and body. Warns if the body carries
    /// borrowed `annotation` marks or attachment media from other content.
    #[arg(long)]
    pub allow_mismatch: bool,

    /// Overwrites the blog post even when it has changed since the version the
    /// document was read at.
    #[arg(long)]
    pub ignore_version: bool,

    /// Writes a body that drops the highlight of open inline comments,
    /// detaching them from the text. Without it such a write is refused. A
    /// comment made after the document was read keeps its highlight without
    /// it, when the text it is on and around has not changed.
    #[arg(long)]
    pub detach_comments: bool,

    /// Writes a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`) as `UNKNOWN_ATTACHMENT`, unlinking them.
    /// Unchanged media already on the blog post keeps its reference from
    /// storage format without this flag; any other unknown media is refused
    /// without it.
    #[arg(long)]
    pub unlink_media: bool,
    /// Sends the write even when the document has the blog post's own title
    /// and body. Without it such a write is skipped, unless `--message` is
    /// given. Confluence may accept the sent write without making a new
    /// version, and the command then says so.
    #[arg(long)]
    pub allow_unchanged: bool,

    /// Writes even though the blog post's draft in the Confluence editor
    /// differs from it, discarding unpublished changes it may hold. Without it
    /// such a write is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// A message to store with the new version, which `confluence history
    /// --blog` shows. A write with a message is sent even when the document
    /// has the blog post's own title and body, except to a draft, which keeps
    /// no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Shows what would change without writing. Reads the blog post to
    /// compare it with the document. With `--upload-images` nothing is
    /// uploaded.
    ///
    /// The first line says the outcome: `would update v6 -> v7`, `no changes`,
    /// `would fail` for a document that is not valid ADF, or `unknown` when
    /// there are no credentials to read the blog post with. A read that fails
    /// is an error, and `--format storage` never says `unknown`.
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,
}

impl From<WriteBlogCommand> for WriteCommand {
    fn from(cmd: WriteBlogCommand) -> Self {
        Self {
            id: cmd.id,
            file: cmd.file,
            format: cmd.format,
            expected_version: cmd.expected_version,
            allow_mismatch: cmd.allow_mismatch,
            ignore_version: cmd.ignore_version,
            detach_comments: cmd.detach_comments,
            unlink_media: cmd.unlink_media,
            allow_unchanged: cmd.allow_unchanged,
            overwrite_editor_draft: cmd.overwrite_editor_draft,
            message: cmd.message,
            force: cmd.force,
            dry_run: cmd.dry_run,
            upload_images: cmd.upload_images,
        }
    }
}

/// Edits one section of a blog post in place.
#[derive(Parser)]
pub struct PatchBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// What to edit.
    #[command(flatten)]
    pub args: crate::cli::atlassian::patch::PatchArgs,

    /// The version of the blog post the edit is based on, as `blog read`
    /// shows it. The edit is refused when the blog post is at another version.
    #[arg(long, value_name = "N")]
    pub version: Option<u32>,

    /// Makes an edit that drops the highlight of open inline comments,
    /// detaching them from the text. Without it such an edit is refused.
    #[arg(long)]
    pub detach_comments: bool,

    /// Makes an edit of a blog post holding media whose attachment
    /// Confluence cannot find (`id=UNKNOWN_MEDIA_ID`) as `UNKNOWN_ATTACHMENT`,
    /// unlinking them. Unchanged media already on the blog post keeps its
    /// reference from storage format without this flag; any other unknown media
    /// is refused without it.
    #[arg(long)]
    pub unlink_media: bool,

    /// Makes an edit even though the blog post's draft in the Confluence
    /// editor differs from it, discarding unpublished changes it may hold.
    /// Without it such an edit is refused.
    #[arg(long)]
    pub overwrite_editor_draft: bool,

    /// A message to store with the new version, which `confluence history
    /// --blog` shows. Nothing is sent, the message included, when the edit
    /// leaves the body as it is. A draft keeps no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

impl From<PatchBlogCommand> for PatchCommand {
    fn from(cmd: PatchBlogCommand) -> Self {
        Self {
            id: cmd.id,
            args: cmd.args,
            version: cmd.version,
            detach_comments: cmd.detach_comments,
            unlink_media: cmd.unlink_media,
            overwrite_editor_draft: cmd.overwrite_editor_draft,
            message: cmd.message,
        }
    }
}

/// Creates a new blog post.
#[derive(Parser)]
pub struct CreateBlogCommand {
    /// Input file containing a JFM document, markdown without frontmatter, or ADF
    /// JSON (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body of a new
    /// blog post on Confluence Server or Data Center; --space and --title are
    /// then required.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// Space key (e.g., "ENG"). Overrides frontmatter; required when the input
    /// has no `space_key`, as with `--format adf`. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Blog post title. Overrides frontmatter; required when the input has no
    /// `title`, as with `--format adf`.
    #[arg(long)]
    pub title: Option<String>,

    /// Creates from a body holding media the new blog post would not show:
    /// media of a stored file, such as a page's attachment, which Confluence
    /// keeps by file name alone (a file of that name uploaded to the blog post
    /// then shows), and media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which it stores as `UNKNOWN_ATTACHMENT`.
    /// Without it such a create is refused.
    #[arg(long)]
    pub unlink_media: bool,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space, and for a published blog post looks the title up
    /// among the blog posts of the day. With `--format storage` only the input
    /// is checked: nothing is read from the site.
    #[arg(long)]
    pub dry_run: bool,
}

impl From<CreateBlogCommand> for CreateCommand {
    fn from(cmd: CreateBlogCommand) -> Self {
        Self {
            file: cmd.file,
            format: cmd.format,
            space: cmd.space,
            title: cmd.title,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: cmd.unlink_media,
            dry_run: cmd.dry_run,
            template: None,
            vars: vec![],
        }
    }
}

/// Deletes a blog post.
#[derive(Parser)]
pub struct DeleteBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it: move the blog post
    /// to the trash, purge it or discard it, or refuse. Reads the blog post to
    /// name it and check its status.
    #[arg(long)]
    pub dry_run: bool,

    /// Deletes the blog post permanently instead of moving it to the trash
    /// (requires space admin). A blog post not yet in the trash is moved there
    /// first; one already there can only be purged.
    #[arg(long)]
    pub purge: bool,

    /// Discards a draft blog post that has never been published. Confluence
    /// deletes it permanently: it does not go to the trash.
    #[arg(long, conflicts_with = "purge")]
    pub draft: bool,
}

impl From<DeleteBlogCommand> for DeleteCommand {
    fn from(cmd: DeleteBlogCommand) -> Self {
        Self {
            id: cmd.id,
            force: cmd.force,
            dry_run: cmd.dry_run,
            purge: cmd.purge,
            draft: cmd.draft,
            recursive: false,
            expect_count: None,
        }
    }
}

/// Publishes a Confluence draft blog post that has never been published, as
/// version 1. Its help is on [`BlogSubcommands::Publish`].
#[derive(Parser)]
pub struct PublishBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be published without publishing it. Reads the blog
    /// post and the site's time zone, and looks its title up among the blog
    /// posts of the space.
    #[arg(long)]
    pub dry_run: bool,
}

impl From<PublishBlogCommand> for PublishCommand {
    fn from(cmd: PublishBlogCommand) -> Self {
        Self {
            id: cmd.id,
            force: cmd.force,
            dry_run: cmd.dry_run,
        }
    }
}

/// Restores a Confluence blog post from the trash, or restores an earlier
/// version. Its help is on [`BlogSubcommands::Restore`].
#[derive(Parser)]
pub struct RestoreBlogCommand {
    /// Confluence blog post ID (e.g., 12345678). Also takes the blog post's URL.
    #[arg(value_parser = pasted_url::blog_post_id)]
    pub id: String,

    /// Restores this earlier version of a published blog post, as a new
    /// version, instead of restoring the blog post from the trash.
    #[arg(long)]
    pub version: Option<u32>,

    /// The message of the new version that `--version` makes.
    #[arg(long, requires = "version")]
    pub message: Option<String>,

    /// Also restores the title the version had (with `--version`). Refused
    /// when another blog post of the space published on the same date holds
    /// that title now.
    #[arg(long, requires = "version")]
    pub restore_title: bool,

    /// Restores a version that lacks the highlight of open inline comments,
    /// detaching them from the text (with `--version`). Without it such a
    /// restore is refused.
    #[arg(long, requires = "version")]
    pub detach_comments: bool,

    /// Restores even though the blog post's draft in the Confluence editor
    /// differs from it, discarding unpublished changes it may hold (with
    /// `--version`). Without it such a restore is refused.
    #[arg(long, requires = "version")]
    pub overwrite_editor_draft: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be restored without restoring it. Reads the blog
    /// post, and looks up among the blog posts of its date the title a
    /// restore from the trash or `--restore-title` brings back. With
    /// `--version`, a blog post with inline-comment highlights also has that
    /// version's body read, and its inline comments when the restore changes
    /// a highlight.
    #[arg(long)]
    pub dry_run: bool,
}

impl From<RestoreBlogCommand> for RestoreCommand {
    fn from(cmd: RestoreBlogCommand) -> Self {
        Self {
            id: cmd.id,
            version: cmd.version,
            message: cmd.message,
            restore_title: cmd.restore_title,
            detach_comments: cmd.detach_comments,
            overwrite_editor_draft: cmd.overwrite_editor_draft,
            force: cmd.force,
            dry_run: cmd.dry_run,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::BlogPostSummary;
    use crate::cli::atlassian::format::ContentFormat;
    use crate::cli::atlassian::helpers::run_read;

    fn list_command(space: Option<&str>, output: OutputFormat) -> ListCommand {
        ListCommand {
            space: space.map(String::from),
            status: Some("current".to_string()),
            sort: Some("-created-date".to_string()),
            cursor: None,
            limit: 10,
            output,
        }
    }

    /// A site with space `ENG` (ID `98765`) holding one blog post, listed in
    /// the space and across the site.
    async fn mock_site() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        let listing = serde_json::json!({"results": [
            {"id": "777", "title": "Release notes", "status": "current", "spaceId": "98765",
             "createdAt": "2026-01-02T03:04:05Z"}
        ]});
        for listed in [
            "/wiki/api/v2/spaces/98765/blogposts",
            "/wiki/api/v2/blogposts",
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(listed))
                .and(wiremock::matchers::query_param("limit", "10"))
                .and(wiremock::matchers::query_param("status", "current"))
                .and(wiremock::matchers::query_param("sort", "-created-date"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&listing))
                .mount(&server)
                .await;
        }
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        (server, ConfluenceApi::new(client))
    }

    async fn listed_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .filter(|p| p.ends_with("blogposts"))
            .collect()
    }

    #[tokio::test]
    async fn list_reads_a_spaces_blog_posts() {
        let (server, api) = mock_site().await;
        run_list(&api, &list_command(Some("ENG"), OutputFormat::Table))
            .await
            .unwrap();
        assert_eq!(
            listed_paths(&server).await,
            ["/wiki/api/v2/spaces/98765/blogposts"]
        );
    }

    #[tokio::test]
    async fn list_reads_every_spaces_blog_posts() {
        let (server, api) = mock_site().await;
        run_list(&api, &list_command(None, OutputFormat::Json))
            .await
            .unwrap();
        assert_eq!(listed_paths(&server).await, ["/wiki/api/v2/blogposts"]);
    }

    #[tokio::test]
    async fn list_reads_a_spaces_blog_posts_by_key_under_a_pat() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/content"))
            .and(wiremock::matchers::query_param("spaceKey", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "5", "title": "News"}]})),
            )
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let mut cmd = list_command(Some("ENG"), OutputFormat::Table);
        cmd.sort = None;
        run_list(&api, &cmd).await.unwrap();
        let sent: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{}?{}", r.url.path(), r.url.query().unwrap_or_default()))
            .collect();
        assert_eq!(
            sent,
            [
                "/rest/api/content?type=blogpost&expand=space,history&limit=10&spaceKey=ENG\
                  &status=current"
            ]
        );
    }

    #[test]
    fn list_takes_a_descending_sort() {
        let cmd = ListCommand::try_parse_from(["list", "--sort", "-created-date"]).unwrap();
        assert_eq!(cmd.sort.as_deref(), Some("-created-date"));
        assert!(cmd.space.is_none());
        assert_eq!(cmd.limit, 25);
    }

    #[test]
    fn posts_listing_handles_empty_partial_and_continued_listings() {
        let empty = posts_listing(&BlogPostSummaryPage {
            results: vec![],
            next_cursor: None,
        });
        assert_eq!(empty.table_view(), "No blog posts found.\n");
        assert_eq!(empty.csv_view(), "\"ID\",STATUS,SPACE,CREATED,TITLE\r\n");
        assert_eq!(empty.plain_view(), "");

        let continued = posts_listing(&BlogPostSummaryPage {
            results: vec![BlogPostSummary {
                id: "1".to_string(),
                title: "Bare".to_string(),
                status: String::new(),
                space_id: None,
                space_key: None,
                author_id: None,
                created_at: None,
            }],
            next_cursor: Some("NEXT".to_string()),
        });
        assert_eq!(
            continued.table_view(),
            "ID  STATUS  SPACE  CREATED  TITLE\n\
             --  ------  -----  -------  -----\n\
             1           -      -        Bare\n\
             \nNext page: --cursor NEXT\n"
        );
        assert_eq!(continued.plain_view(), "1\t\t\t\tBare\n");
    }

    #[test]
    fn the_space_column_shows_the_key_and_falls_back_to_the_id() {
        let post = |id: &str, key: Option<&str>| BlogPostSummary {
            id: id.to_string(),
            title: "T".to_string(),
            status: "current".to_string(),
            space_id: Some("98765".to_string()),
            space_key: key.map(String::from),
            author_id: None,
            created_at: None,
        };
        let listing = posts_listing(&BlogPostSummaryPage {
            results: vec![post("1", Some("ENG")), post("2", None)],
            next_cursor: None,
        });
        assert_eq!(
            listing.plain_view(),
            "1\tcurrent\tENG\t\tT\n2\tcurrent\t98765\t\tT\n"
        );
    }

    #[tokio::test]
    async fn read_writes_a_blog_posts_document() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Hello\"}]}]}"}}
                }),
            ))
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
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.md");
        run_read(
            "777",
            out.to_str(),
            &ContentFormat::Jfm,
            &api.content(ConfluenceContentType::BlogPost),
            &server.uri(),
        )
        .await
        .unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(
            written.starts_with("---\ntype: confluence\ncontent_type: blogpost\n"),
            "{written}"
        );
        assert!(written.contains("page_id: '777'"), "{written}");
        assert!(written.contains("Hello"), "{written}");
    }

    #[tokio::test]
    async fn read_rendered_reads_the_blog_posts_export_view() {
        use crate::test_support::{assert_rendered_macros, mount_rendered, RENDERED_MACRO_HTML};

        let server = wiremock::MockServer::start().await;
        mount_rendered(
            &server,
            ConfluenceContentType::BlogPost,
            Some(2),
            RENDERED_MACRO_HTML,
        )
        .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.md");
        let cmd = ReadCommand::try_parse_from([
            "read",
            "12345",
            "--rendered",
            "--version",
            "2",
            "--out-file",
            out.to_str().unwrap(),
        ])
        .unwrap();

        run_read_blog_post(&api, &cmd, &server.uri()).await.unwrap();

        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("content_type: blogpost\n"), "{written}");
        assert_rendered_macros(&written);
        assert!(
            ReadCommand::try_parse_from(["read", "1", "--rendered", "--format", "adf"]).is_err()
        );
        assert!(
            ReadCommand::try_parse_from(["read", "1", "--rendered", "--format", "storage"])
                .is_err()
        );
    }

    #[tokio::test]
    async fn read_storage_reads_the_blog_posts_storage_body() {
        let storage_xml = "<p>Blog storage</p>";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("body-format", "storage"))
            .and(wiremock::matchers::query_param("version", "2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "status": "historical",
                    "spaceId": "98765",
                    "version": {"number": 2},
                    "body": {"storage": {"representation": "storage", "value": storage_xml}}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.xml");
        let cmd = ReadCommand::try_parse_from([
            "read",
            "777",
            "--format",
            "storage",
            "--version",
            "2",
            "--out-file",
            out.to_str().unwrap(),
        ])
        .unwrap();

        run_read_blog_post(&api, &cmd, &server.uri()).await.unwrap();

        assert_eq!(std::fs::read_to_string(&out).unwrap(), storage_xml);
    }

    #[tokio::test]
    async fn read_with_a_version_reads_that_version_of_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .and(wiremock::matchers::query_param("version", "1"))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "historical",
                    "spaceId": "98765", "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"First draft\"}]}]}"}}
                }),
            ))
            .expect(1)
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
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post-v1.md");
        let cmd = ReadCommand {
            id: "777".to_string(),
            out_file: Some(out.to_str().unwrap().to_string()),
            format: ConfluenceReadFormat::Jfm,
            version: Some(1),
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        run_read_blog_post(&api, &cmd, &server.uri()).await.unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("content_type: blogpost"), "{written}");
        assert!(written.contains("version: 1"), "{written}");
        assert!(written.contains("First draft"), "{written}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edit_reads_the_blog_post_before_opening_an_editor() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        // The read fails, so no editor is opened.
        let err = BlogCommand {
            command: BlogSubcommands::Edit(EditBlogCommand {
                message: None,
                id: "777".to_string(),
                upload_images: false,
            }),
        }
        .execute()
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    #[test]
    fn read_and_edit_parse_their_arguments() {
        let read = ReadCommand::try_parse_from(["read", "777", "--version", "3"]).unwrap();
        assert_eq!(read.version, Some(3));
        let edit = EditBlogCommand::try_parse_from(["edit", "777"]).unwrap();
        assert_eq!(edit.id, "777");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_and_read_run_through_execute() {
        let (server, _api) = mock_site().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "id": "777", "title": "Release notes", "status": "current",
                    "spaceId": "98765", "version": {"number": 2},
                    "body": {"atlas_doc_format": {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
                }),
            ))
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
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("post.md");
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        BlogCommand {
            command: BlogSubcommands::List(list_command(Some("ENG"), OutputFormat::Json)),
        }
        .execute()
        .await
        .unwrap();
        BlogCommand {
            command: BlogSubcommands::Read(ReadCommand {
                id: "777".to_string(),
                out_file: Some(out.to_str().unwrap().to_string()),
                format: ConfluenceReadFormat::Jfm,
                version: None,
                web: crate::cli::atlassian::web::WebArgs::default(),
                rendered: false,
                section: crate::cli::atlassian::section::SectionArgs::default(),
            }),
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(
            listed_paths(&server).await,
            ["/wiki/api/v2/spaces/98765/blogposts"]
        );
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("content_type: blogpost"), "{written}");
        assert!(written.contains("page_id: '777'"), "{written}");
    }

    #[test]
    fn blog_commands_become_the_page_commands_without_page_only_flags() {
        let write = WriteCommand::from(WriteBlogCommand {
            message: None,
            id: "777".to_string(),
            file: Some("post.md".to_string()),
            format: ConfluenceWriteFormat::Adf,
            expected_version: None,
            allow_mismatch: true,
            ignore_version: true,
            detach_comments: true,
            unlink_media: true,
            allow_unchanged: true,
            overwrite_editor_draft: true,
            force: true,
            dry_run: true,
            upload_images: true,
        });
        assert_eq!(write.id, "777");
        assert!(write.upload_images);
        assert!(write.allow_mismatch && write.ignore_version && write.force && write.dry_run);
        assert!(write.detach_comments && write.unlink_media && write.allow_unchanged);
        assert!(write.overwrite_editor_draft);

        let create = CreateCommand::from(CreateBlogCommand {
            file: None,
            format: ConfluenceWriteFormat::Jfm,
            space: Some("ENG".to_string()),
            title: Some("T".to_string()),
            unlink_media: true,
            dry_run: true,
        });
        assert!(create.parent.is_none());
        assert!(create.unlink_media && create.dry_run);
        assert_eq!(create.space.as_deref(), Some("ENG"));

        let patch = PatchCommand::from(PatchBlogCommand {
            message: None,
            id: "777".to_string(),
            args: crate::cli::atlassian::patch::PatchArgs {
                file: None,
                section: None,
                level: None,
                occurrence: None,
                append: false,
                find: None,
                replace: None,
                all: false,
                nth: None,
                format: ContentFormat::Jfm,
                force: true,
                dry_run: false,
                upload_images: false,
            },
            version: Some(2),
            detach_comments: true,
            unlink_media: true,
            overwrite_editor_draft: true,
        });
        assert!(patch.detach_comments && patch.unlink_media && patch.overwrite_editor_draft);

        let delete = DeleteCommand::from(DeleteBlogCommand {
            id: "777".to_string(),
            force: true,
            dry_run: false,
            purge: true,
            draft: false,
        });
        assert!(delete.force && delete.purge && !delete.dry_run && !delete.draft);

        let discard = DeleteCommand::from(DeleteBlogCommand {
            id: "777".to_string(),
            force: false,
            dry_run: true,
            purge: false,
            draft: true,
        });
        assert!(discard.draft && discard.dry_run && !discard.purge);

        let publish = PublishCommand::from(PublishBlogCommand {
            id: "777".to_string(),
            force: true,
            dry_run: true,
        });
        assert_eq!(publish.id, "777");
        assert!(publish.force && publish.dry_run);

        let restore = RestoreCommand::from(RestoreBlogCommand {
            id: "777".to_string(),
            version: Some(2),
            message: Some("back".to_string()),
            restore_title: true,
            detach_comments: true,
            overwrite_editor_draft: true,
            force: true,
            dry_run: true,
        });
        assert_eq!(restore.id, "777");
        assert_eq!(restore.version, Some(2));
        assert_eq!(restore.message.as_deref(), Some("back"));
        assert!(restore.restore_title && restore.detach_comments);
        assert!(restore.overwrite_editor_draft);
        assert!(restore.force && restore.dry_run);
    }

    #[test]
    fn blog_restore_options_need_a_version() {
        use clap::CommandFactory;
        for flag in [
            "--message=x",
            "--restore-title",
            "--detach-comments",
            "--overwrite-editor-draft",
        ] {
            let err = RestoreBlogCommand::command()
                .try_get_matches_from(["restore", "777", flag])
                .unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag}"
            );
        }
        let publish = PublishBlogCommand::try_parse_from(["publish", "777", "--dry-run"]).unwrap();
        assert!(publish.dry_run && !publish.force);
    }

    #[test]
    fn blog_delete_draft_conflicts_with_purge() {
        use clap::CommandFactory;
        let err = DeleteBlogCommand::command()
            .try_get_matches_from(["delete", "1", "--draft", "--purge"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        let matches = DeleteBlogCommand::command()
            .try_get_matches_from(["delete", "1", "--draft"])
            .unwrap();
        assert!(matches.get_flag("draft"));
    }

    #[tokio::test]
    async fn every_subcommand_needs_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("body.json");
        std::fs::write(&body, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();
        let body = Some(body.to_str().unwrap().to_string());
        let commands = [
            BlogSubcommands::Write(WriteBlogCommand {
                message: None,
                id: "777".to_string(),
                file: body.clone(),
                format: ConfluenceWriteFormat::Adf,
                expected_version: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                force: true,
                dry_run: false,
                upload_images: false,
            }),
            BlogSubcommands::Create(CreateBlogCommand {
                file: body,
                format: ConfluenceWriteFormat::Adf,
                space: Some("ENG".to_string()),
                title: Some("T".to_string()),
                unlink_media: false,
                dry_run: false,
            }),
            BlogSubcommands::List(list_command(None, OutputFormat::Table)),
            BlogSubcommands::Read(ReadCommand {
                id: "777".to_string(),
                out_file: None,
                format: ConfluenceReadFormat::Jfm,
                version: Some(1),
                web: crate::cli::atlassian::web::WebArgs::default(),
                rendered: false,
                section: crate::cli::atlassian::section::SectionArgs::default(),
            }),
            BlogSubcommands::Edit(EditBlogCommand {
                message: None,
                id: "777".to_string(),
                upload_images: false,
            }),
            BlogSubcommands::Delete(DeleteBlogCommand {
                id: "777".to_string(),
                force: true,
                dry_run: false,
                purge: false,
                draft: false,
            }),
            BlogSubcommands::Publish(PublishBlogCommand {
                id: "777".to_string(),
                force: true,
                dry_run: false,
            }),
            BlogSubcommands::Restore(RestoreBlogCommand {
                id: "777".to_string(),
                version: None,
                message: None,
                restore_title: false,
                detach_comments: false,
                overwrite_editor_draft: false,
                force: true,
                dry_run: false,
            }),
        ];
        for command in commands {
            assert!(BlogCommand { command }.execute().await.is_err());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn patch_edits_a_section_of_the_blog_post() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use crate::test_support::{mount_sectioned_content, put_bodies};
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "777").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let command = BlogSubcommands::Patch(PatchBlogCommand {
            message: None,
            overwrite_editor_draft: false,
            id: "777".to_string(),
            args: crate::cli::atlassian::patch::PatchArgs {
                file: None,
                section: None,
                level: None,
                occurrence: None,
                append: false,
                find: Some("Run".to_string()),
                replace: Some("Start".to_string()),
                all: false,
                nth: None,
                format: ContentFormat::Jfm,
                force: true,
                dry_run: false,
                upload_images: false,
            },
            version: Some(3),
            detach_comments: false,
            unlink_media: false,
        });
        BlogCommand { command }.execute().await.unwrap();
        let sent = put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0]["body"]["value"]
            .as_str()
            .unwrap()
            .contains("Start it."));
    }

    #[tokio::test]
    async fn a_blank_message_is_refused_before_any_credential_is_needed() {
        // Issue rust-works/jiraiya#509.
        let cmd = EditBlogCommand {
            id: "777".to_string(),
            message: Some("  ".to_string()),
            upload_images: false,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
    }

    #[test]
    fn the_message_of_a_blog_write_or_patch_reaches_the_shared_command() {
        let write = WriteBlogCommand::try_parse_from(["write", "777", "--message", "Why"]).unwrap();
        assert_eq!(WriteCommand::from(write).message.as_deref(), Some("Why"));
        let patch = PatchBlogCommand::try_parse_from([
            "patch",
            "777",
            "--find",
            "a",
            "--replace",
            "b",
            "--message",
            "Why",
        ])
        .unwrap();
        assert_eq!(PatchCommand::from(patch).message.as_deref(), Some("Why"));
    }

    // ── attachment: references and --upload-images (issue #890) ─────

    use crate::test_support::image_upload::{self, MEDIA_ID, OLD_MEDIA_ID};

    /// The document of blog post `777` at `version`, embedding the attachment
    /// `old.png` and the local image `shot.png`.
    fn document_with_images(instance: &str, version: u32) -> String {
        format!(
            "---\ntype: confluence\ncontent_type: blogpost\ninstance: {instance}\n\
             page_id: '777'\ntitle: My Post\nspace_key: ENG\nversion: {version}\n---\n\n\
             ![o](attachment:old.png)\n\n![s](shot.png)\n"
        )
    }

    /// Runs `confluence blog write 777 --upload-images` with `flags` of the
    /// [`document_with_images`] at `version`; returns its result, its warnings
    /// and notes, and the site it went to.
    #[allow(clippy::future_not_send)]
    async fn write_blog_post_with_images(
        version: u32,
        flags: &[&str],
    ) -> (Result<()>, Vec<String>, wiremock::MockServer) {
        let server = image_upload::confluence().await;
        image_upload::add_blog_post(&server).await;
        image_upload::attach_old_png(&server, "blogposts", "777").await;
        let (_dir, file) = image_upload::body_file(&document_with_images(&server.uri(), version));
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let args = ["blog", "write", "777", file.as_str(), "--upload-images"]
            .into_iter()
            .chain(flags.iter().copied());
        let command = BlogCommand::try_parse_from(args).unwrap();
        let (result, warnings, notes) = Box::pin(crate::atlassian::warnings::collect_with_notes(
            command.execute(),
        ))
        .await;
        (result, [warnings, notes].concat(), server)
    }

    #[tokio::test]
    async fn a_blog_write_embeds_an_attachment_and_uploads_a_local_image() {
        let (result, said, server) = write_blog_post_with_images(3, &["--force"]).await;
        result.unwrap();
        assert_eq!(
            image_upload::writes(&server).await,
            [
                "POST /wiki/rest/api/content/777/child/attachment",
                "PUT /wiki/api/v2/blogposts/777",
            ]
        );
        let adf = image_upload::sent_adf(&server, "PUT /wiki/api/v2/blogposts/777").await;
        for expected in [OLD_MEDIA_ID, MEDIA_ID, "contentId-777"] {
            assert!(adf.contains(expected), "{expected}: {adf}");
        }
        assert_eq!(
            said,
            ["Uploaded 1 image(s) to blog post 777: shot.png (id att1)"]
        );
    }

    #[tokio::test]
    async fn a_refused_or_dry_run_blog_write_uploads_nothing() {
        let (result, said, server) = write_blog_post_with_images(2, &["--force"]).await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("--ignore-version"), "{error}");
        assert!(said.is_empty(), "{said:?}");
        assert!(image_upload::writes(&server).await.is_empty());

        let (result, said, server) = write_blog_post_with_images(3, &["--dry-run"]).await;
        result.unwrap();
        assert!(
            said.iter()
                .any(|line| line
                    .starts_with("Dry run: would upload 1 local image(s) to blog post 777")),
            "{said:?}"
        );
        assert!(image_upload::writes(&server).await.is_empty());
    }
}
