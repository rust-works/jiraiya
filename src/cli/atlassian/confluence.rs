//! Confluence CLI subcommands.

pub(crate) mod access;
pub(crate) mod archive;
pub(crate) mod attachment;
pub(crate) mod blog;
pub(crate) mod bulk;
pub(crate) mod children;
pub(crate) mod comment;
pub(crate) mod compare;
pub(crate) mod content_item;
pub(crate) mod copy;
pub(crate) mod create;
pub(crate) mod delete;
pub(crate) mod download;
pub(crate) mod edit;
pub(crate) mod folder;
pub(crate) mod group;
pub(crate) mod history;
pub(crate) mod label;
pub(crate) mod likes;
pub(crate) mod long_task;
pub(crate) mod move_page;
pub(crate) mod open;
pub(crate) mod patch;
pub(crate) mod permissions;
pub(crate) mod property;
pub(crate) mod publish;
pub(crate) mod push;
pub(crate) mod queue;
pub(crate) mod read;
pub(crate) mod restore;
pub(crate) mod restriction;
pub(crate) mod search;
pub(crate) mod set_owner;
pub(crate) mod space;
pub(crate) mod stale;
pub(crate) mod status;
pub(crate) mod storage;
pub(crate) mod stored;
pub(crate) mod sync;
pub(crate) mod task;
pub(crate) mod template;
pub(crate) mod user;
pub(crate) mod views;
pub(crate) mod watcher;
pub(crate) mod write;

use anyhow::Result;
use clap::{Parser, Subcommand};

/// Confluence page management, search, and more.
#[derive(Parser)]
pub struct ConfluenceCommand {
    /// The Confluence subcommand to execute.
    #[command(subcommand)]
    pub command: ConfluenceSubcommands,

    /// `--instance`, inherited by every Confluence subcommand.
    #[command(flatten)]
    pub instance: super::InstanceArg,
}

/// Confluence subcommands.
#[derive(Subcommand)]
pub enum ConfluenceSubcommands {
    /// Manages comments on a Confluence page or blog post.
    Comment(comment::CommentCommand),
    /// Fetches a Confluence page and outputs it as JFM markdown, ADF JSON, storage format or, with `--rendered`, as it shows (mirrors the `confluence_read` MCP tool).
    ///
    /// The output carries the `annotation-id` spans that anchor inline
    /// comments, and the `localId` attributes of task items and other stateful
    /// nodes. Preserve them verbatim when editing so a later `write` does not
    /// detach those comments.
    ///
    /// `--format storage` outputs the raw Confluence XHTML storage body
    /// (read-only: no command writes it back).
    ///
    /// Any author/version metadata is returned as Atlassian account IDs — resolve
    /// them to display names with `jiraiya confluence user get`.
    ///
    /// `--section` outputs only the section under one heading, which
    /// `confluence patch --section` takes back and `confluence write` refuses.
    Read(read::ReadCommand),
    /// Opens a Confluence page or blog post in the web browser, or prints its URL.
    ///
    /// The URL is built from the instance URL and no request is sent. With
    /// `--print` (or `--no-browser`), or when there is no display to open it
    /// on (an SSH session on macOS or Windows, or neither `DISPLAY` nor
    /// `WAYLAND_DISPLAY` set on Linux), the URL is printed instead.
    Open(open::OpenCommand),
    /// Pushes content to a Confluence page (mirrors the `confluence_write` MCP tool).
    ///
    /// This fully replaces the page body. Edit the JFM produced by `read`
    /// rather than writing a fresh body, and keep its `annotation-id` spans
    /// and `localId` attributes intact.
    ///
    /// With a JFM document, the body and title are written. The document is also
    /// compared with the page: one that describes another page, site or content
    /// type is refused (when the ID is not a page's, such as a blog post's, the
    /// error names the command for it instead), as is a changed `space_key`,
    /// `parent_id` or `status`, or a `version` the page has moved on from. A
    /// draft stays a draft, and trashed or archived pages are not written.
    ///
    /// An inline comment is anchored by the span around the text it highlights:
    /// a body that drops the span of an open comment would detach it (it stays
    /// open but highlights nothing), so such a write is refused (dry run
    /// included) unless `--detach-comments` is given; `--force` does not skip
    /// this check.
    ///
    /// Unchanged media on the page whose attachment Confluence cannot find
    /// (read as `id=UNKNOWN_MEDIA_ID`, as when the attachment is in the trash)
    /// keeps its original `ri:attachment` reference from the page's storage
    /// format; any other unknown media would be stored as `UNKNOWN_ATTACHMENT`
    /// and is refused (dry run included) unless `--unlink-media` is given.
    ///
    /// A document with the page's own title and body is not written, since there
    /// is nothing to change, unless `--allow-unchanged` or `--message` is given.
    ///
    /// Confluence overwrites the page's draft in its editor with what is written,
    /// so a write to a published page whose draft differs from it, and may hold
    /// unpublished changes, is refused (dry run included) unless
    /// `--overwrite-editor-draft` is given; `--force` does not skip this check.
    Write(write::WriteCommand),
    /// Edits one section of a Confluence page in place (mirrors the `confluence_patch` MCP tool).
    ///
    /// Replaces the body of the section under a heading (`--section`), appends
    /// to it (`--append`), or replaces text (`--find`/`--replace`), leaving the
    /// rest of the page identical in ADF, inline-comment highlights and macros
    /// included. `--dry-run` shows the change as a diff. The page is read,
    /// edited and written back on condition that nobody changed it in between;
    /// `--version` also refuses a page that is no longer at the version you read.
    ///
    /// An edit that drops the highlight of an open inline comment would detach
    /// the comment from the text, so it is refused (dry run included) unless
    /// `--detach-comments` is given; `--force` does not skip this check.
    ///
    /// An edit of a published page whose draft in the Confluence editor differs
    /// from it, and may hold unpublished changes, is refused the same way unless
    /// `--overwrite-editor-draft` is given.
    Patch(patch::PatchCommand),
    /// Interactive fetch-edit-push cycle for a Confluence page.
    Edit(edit::EditCommand),
    /// Searches Confluence content using CQL (mirrors the `confluence_search` MCP tool).
    Search(search::SearchCommand),
    /// Creates a new Confluence page (mirrors the `confluence_create` MCP tool).
    ///
    /// The page is published, unless the document's frontmatter says
    /// `status: draft`. With `--template`, the page is created from a template's
    /// body instead of an input file, and given the template's labels.
    ///
    /// `--private` creates a page only you can view and edit, which needs a
    /// Confluence plan with page restrictions. `--root-level` creates it at the
    /// root level of the space, with no parent, and `--live` creates a live
    /// doc.
    ///
    /// A body holding media the new page would not show is refused (dry run
    /// included) unless `--unlink-media` is given: media of a stored file, as in
    /// a read of another page, since a new page has no attachments, and media
    /// whose attachment Confluence cannot find. External (URL) media is sent as
    /// it is. To keep such media, create the page without them and add them with
    /// `write`, which keeps a link to the attachments where they are.
    Create(create::CreateCommand),
    /// Deletes a Confluence page, alone or with its subtree, or discards a draft (mirrors the `confluence_delete` MCP tool).
    ///
    /// A page is moved to the space's trash. On Confluence Cloud the pages and
    /// folders under it are not deleted unless `--recursive` is given: without
    /// it they move up to its parent, and restoring the page does not move
    /// them back. The question and `--dry-run` say where they go. The result
    /// names the page or folder it was under: a restore from the trash puts it
    /// under the space's home page instead.
    ///
    /// `--recursive` (Confluence Cloud only) walks every page and folder under
    /// the page, lists the whole subtree on `--dry-run` and before asking, and
    /// moves them to the trash leaves first so nothing is reparented upward.
    /// It refuses a subtree holding non-current items (such as unpublished
    /// drafts) or content types jiraiya cannot trash, and cannot be combined
    /// with `--purge` or `--draft`.
    Delete(delete::DeleteCommand),
    /// Publishes a Confluence draft that has never been published (mirrors the `confluence_publish` MCP tool).
    ///
    /// A published page is refused: the API cannot publish its unpublished
    /// changes. Publish them in the Confluence editor after checking them there, as
    /// a change made through the API can leave the editor's draft out of date.
    Publish(publish::PublishCommand),
    /// Restores a Confluence page from the trash, or an earlier version of it (mirrors the `confluence_restore` MCP tool).
    ///
    /// Without `--version`, a trashed page returns with its old title, body
    /// and version number, but not to its old place: Confluence puts it under
    /// the space's home page, and child pages that moved up when it was
    /// deleted stay where they are. The result names the parent it is under;
    /// move it with `confluence move`. A page whose title another page has
    /// taken since is refused. With `--version`, Confluence makes a new
    /// version holding that version's body, keeping the current title unless
    /// `--restore-title` is given. A version whose body lacks the highlight of
    /// an open inline comment would detach the comment from the text, so it is
    /// refused (dry run included) unless `--detach-comments` is given;
    /// `--force` does not skip this check.
    ///
    /// Confluence replaces the body of the page's draft in its editor with the
    /// restored one, so a `--version` restore of a page whose draft differs
    /// from it, and may hold unpublished changes, is refused the same way
    /// unless `--overwrite-editor-draft` is given.
    ///
    /// A `--version` restore of a live doc warns: it replaces what is being
    /// typed in the doc at once, and the draft check does not see typed text
    /// until the editor has saved it.
    Restore(restore::RestoreCommand),
    /// Changes the owner of a Confluence page (mirrors the `confluence_set_owner` MCP tool).
    ///
    /// The page's stored title and body are sent back with the new owner. Only a
    /// published page's owner is changed: the API has no way to change a blog
    /// post's, and Confluence keeps that of a space's home page. Only the owner
    /// or an administrator of the space or of Confluence may change it, and the
    /// new owner needs access to the space and permission to edit the page.
    /// Once the page is another account's, only that account or such an
    /// administrator can change it back, so the command asks first unless
    /// `--force`.
    ///
    /// A page the account already owns is not written, unless
    /// `--allow-unchanged` is given.
    ///
    /// Confluence overwrites the page's draft in its editor with what is sent,
    /// so a page whose draft differs from it, and may hold unpublished changes,
    /// is refused (dry run included) unless `--overwrite-editor-draft` is
    /// given. So is a page holding media whose attachment Confluence cannot
    /// find, which sending the body back would unlink: restore the attachment,
    /// or remove the media from the page, first. A live doc's owner is changed
    /// with a warning, as text being typed in it can be replaced.
    SetOwner(set_owner::SetOwnerCommand),
    /// Moves or reparents a Confluence page or folder (mirrors the `confluence_move` MCP tool).
    ///
    /// Everything under what moves goes with it. The target is a page or folder:
    /// the new parent with `--position append`, a sibling with `before` and
    /// `after`. What moves goes to the target's space. A target in another space
    /// is refused unless `--allow-cross-space` is passed, as moving changes
    /// permissions, URLs and search scope. Blog posts, and content in the
    /// trash, cannot be moved or be targets.
    ///
    /// The output is the new position as YAML: `id`, `title`, `space_key`,
    /// `parent_id` and `ancestors`, and `previous_space_key` when the space
    /// changed. A move that happened succeeds even if the new position cannot be
    /// read back: the output then has a `warning` in place of what was not read.
    Move(move_page::MoveCommand),
    /// Copies a Confluence page, alone or with its descendants, under a parent or to the top of a space (mirrors the `confluence_copy` MCP tool).
    ///
    /// The copy carries the source page's attachments, labels and properties, but
    /// not its restrictions, unless `--include` says otherwise. A page hierarchy
    /// copy runs as a Confluence long-running task, which the command waits for
    /// unless `--no-wait` is given. Titles must be unique within a space, so a
    /// hierarchy copy into the source's own space needs `--title-prefix` or
    /// `--title-replace`.
    Copy(copy::CopyCommand),
    /// Archives Confluence pages (mirrors the `confluence_archive` MCP tool).
    ///
    /// Only current pages are archived, as a Confluence long-running task,
    /// which the command waits for unless `--no-wait` is given. Pages and
    /// folders under an archived page that are not named are not archived:
    /// they stay current and move up. The question and `--dry-run` list those
    /// directly under it.
    ///
    /// jiraiya has no way to unarchive a page, as Atlassian publishes no API
    /// for it: restore it in Confluence. Archiving needs Confluence Standard or
    /// higher, and several pages in one command need Premium or Enterprise.
    Archive(archive::ArchiveCommand),
    /// Shows Confluence long-running tasks, such as a page hierarchy copy or an archive.
    LongTask(long_task::LongTaskCommand),
    /// Reads and changes the status of Confluence pages and blog posts: the coloured label beside the title.
    ///
    /// Confluence's API calls it the content state. It is not whether content
    /// is current, a draft or archived, which `status get` reports too.
    Status(status::StatusCommand),
    /// Manages labels on Confluence pages and blog posts.
    ///
    /// Each subcommand takes either's ID, and says which it is. `--blog` says the
    /// ID is a blog post's, and a page's is then refused, as is a folder or other
    /// content with or without it.
    Label(label::LabelCommand),
    /// Manages attachments on Confluence pages.
    Attachment(attachment::AttachmentCommand),
    /// Creates, reads, deletes and restores Confluence folders.
    Folder(folder::FolderCommand),
    /// Creates, reads and deletes Confluence whiteboards.
    ///
    /// Confluence Cloud only. Deleting a whiteboard moves it to the space's
    /// trash and never purges it.
    Whiteboard(content_item::WhiteboardCommand),
    /// Creates, reads and deletes Confluence databases.
    ///
    /// Confluence Cloud only. Deleting a database moves it to the space's
    /// trash and never purges it.
    Database(content_item::DatabaseCommand),
    /// Creates, reads and deletes Confluence Smart Links (embeds) in the content tree.
    ///
    /// Confluence Cloud only. Deleting a Smart Link moves it to the space's
    /// trash and never purges it.
    #[command(visible_alias = "embed")]
    SmartLink(content_item::SmartLinkCommand),
    /// Recursively downloads a Confluence page tree, or a blog post (mirrors the `confluence_download` MCP tool).
    ///
    /// Pages inside folders, whiteboards and databases are included. The command
    /// fails if any page or attachment could not be downloaded, or the children of
    /// any item could not be listed. `manifest.json` in the output directory
    /// records every page downloaded there, including by earlier runs.
    ///
    /// Takes either a single root page or folder ID (positional) or a space key
    /// (`--space`), from which every top-level page in the space becomes
    /// a separate root in the download tree. With `--blog`, the ID is a blog
    /// post's, which is downloaded on its own: a blog post has no children.
    Download(download::DownloadCommand),
    /// Publishes a local Markdown folder as a Confluence page tree (mirrors the `confluence_push` MCP tool).
    ///
    /// Walks `.md` files in `DIR` in parent-before-child order, creating new
    /// pages and updating pages tracked in `manifest.json`. Supports both
    /// hand-authored folders (`index.md`, sibling `.md` files, and
    /// `<sub/>/index.md` or `<sub/>.md` pairs) and `confluence download`
    /// directories. Hidden entries and `attachments/` directories are skipped
    /// during page discovery.
    ///
    /// Local images (`![alt](path.png)`) inside `DIR`, on a line of their own
    /// or among text, are uploaded (or updated when their SHA-256 changes) as
    /// attachments on their page, and relative `.md` links between pages in
    /// `DIR` are rewritten to their Confluence page URLs. `--dry-run` shows
    /// planned creates, attachment actions and unified JFM diffs without
    /// writing.
    ///
    /// An image is uploaded under the rules of `--upload-images`: a relative
    /// path, an image extension, a regular file (not a symbolic link) that is
    /// inside `DIR` once resolved, of at most 25 MiB. An image that breaks one
    /// fails the push, dry runs included, before anything is uploaded or
    /// written.
    ///
    /// Confluence Cloud only.
    Push(push::PushCommand),
    /// Lists child pages of a Confluence page or top-level pages in a space (mirrors the `confluence_children` MCP tool).
    ///
    /// Folders, whiteboards and other content that can hold pages are listed too,
    /// marked with their type.
    Children(children::ChildrenCommand),
    /// Lists version history (metadata) for a Confluence page or blog post (mirrors the `confluence_history` MCP tool).
    ///
    /// On Confluence Cloud, authors are Atlassian account IDs: resolve them to
    /// display names with `jiraiya confluence user get`. On Server/Data Center
    /// they are user names.
    History(history::HistoryCommand),
    /// Copies a page's comments and version history into a local store.
    ///
    /// Reads footer and inline comments, replies, resolution statuses, the
    /// version history and the page texts needed to place comments, one page
    /// at a time, and keeps them in a private per-user folder (or
    /// `JIRAIYA_STORE_DIR`). A file given as the page is never changed. A
    /// comment that is no longer listed (deleted, or hidden from you) is kept
    /// and recorded as such.
    ///
    /// Nothing is sent to Confluence without `--send`, which lists the comment
    /// changes queued for the page (`confluence comment queue`) and asks
    /// before sending them. Anything unclear is held in the queue with the
    /// reason, to be dropped or queued again. With `comments.send` set to
    /// `auto` in `~/.jiraiya/settings.json`, and only there, a sync sends what
    /// is queued without `--send` and without asking; `--no-send` only syncs.
    ///
    /// With `comments.store` set to `repo`, in that file or in the
    /// `.jiraiya/settings.json` of the git repository the command is run in,
    /// comments are also written to `.jiraiya/confluence` in the repository,
    /// to be committed. Page texts and the queue stay private.
    ///
    /// Confluence Cloud only.
    Sync(sync::SyncCommand),
    /// Compares two versions of a Confluence page or blog post (structural diff).
    Compare(compare::CompareCommandGroup),
    /// Confluence user operations.
    User(user::UserCommand),
    /// Confluence group operations.
    Group(group::GroupCommand),
    /// Lists, reads, creates, updates and deletes Confluence spaces, and lists their pages.
    Space(space::SpaceCommand),
    /// Lists, reads, edits, writes, creates, deletes, publishes and restores Confluence blog posts.
    Blog(blog::BlogCommand),
    /// Manages watchers on Confluence pages.
    Watcher(watcher::WatcherCommand),
    /// Manages read/update restrictions on Confluence pages, blog posts and folders.
    Restriction(restriction::RestrictionCommand),
    /// Shows and changes the general access and specific access of Confluence content.
    ///
    /// General access is whether an item is open, edit-restricted or view-restricted, and specific access lists the users and groups a restriction lets in. Confluence keeps the two apart, so each is changed on its own. Takes a page, blog post, folder, whiteboard or database.
    ///
    /// Confluence Cloud only. Content restrictions need Confluence Standard or higher.
    Access(access::AccessCommand),
    /// Checks the operations the authenticated user may perform on Confluence content or a space (mirrors the `confluence_permissions` MCP tool).
    ///
    /// Give a content ID (page, blog post, folder, whiteboard, database, or
    /// Smart Link; also takes a page or blog post URL) or `--space` (space key,
    /// numeric ID, or URL). Pass `--operation` (repeatable or comma-separated,
    /// as `<operation>` or `<operation>:<target_type>`, e.g. `update` or
    /// `create:page`) to test specific actions against Confluence's permitted
    /// operations.
    ///
    /// Confluence Cloud only.
    Permissions(permissions::PermissionsCommand),
    /// Lists, completes and reopens Confluence tasks (action items).
    Task(task::TaskCommand),
    /// Lists, reads, creates, updates and deletes Confluence page templates; `create --template` creates a page from one.
    Template(template::TemplateCommand),
    /// Shows how often Confluence pages and blog posts were viewed (mirrors the `confluence_views` MCP tool).
    ///
    /// Each ID gets its total views and its number of distinct viewers, as
    /// counts: nobody is named. `--from` counts from the start of a date
    /// instead. A folder gets counts too. An ID with no counts, such as a
    /// draft's or one you cannot view, fails the command.
    ///
    /// Confluence Cloud only. Page analytics needs a paid Confluence plan.
    Views(views::ViewsCommand),
    /// Shows the like count and users who liked a Confluence page, blog post or comment (mirrors the `confluence_likes` MCP tool).
    ///
    /// Defaults to a page ID; pass `--blog`, `--footer-comment` or
    /// `--inline-comment` for a blog post or comment. `--count-only` skips
    /// fetching the liker list. Users are returned as Atlassian account IDs —
    /// resolve them to display names with `jiraiya confluence user get`.
    ///
    /// Read-only: Atlassian publishes no REST API to like or unlike content.
    /// Confluence Cloud only.
    Likes(likes::LikesCommand),
    /// Finds Confluence pages nobody has changed in a long time, with their views (mirrors the `confluence_stale_pages` MCP tool).
    ///
    /// Lists what has not been changed in `--days` days (default 180), the
    /// oldest change first, with each one's views and distinct viewers.
    /// `--max-views` keeps only what was viewed at most that often, counted
    /// from `--views-from` when given. `--space` and `--under` narrow the
    /// search, and `--type page,blogpost` takes blog posts too.
    ///
    /// The views are read one page at a time, a few at once, for at most
    /// `--scan-limit` stale pages (default 500), and listing stops at
    /// `--limit` (default 25). The output says when pages were left
    /// unexamined. Nothing on the site is changed.
    ///
    /// Confluence Cloud only. Page analytics needs a paid Confluence plan.
    Stale(stale::StaleCommand),
    /// Changes every page or blog post a CQL query matches: labels, moves, deletes, restrictions and watches.
    ///
    /// Each subcommand takes `--cql`. Run it with `--dry-run` first, which
    /// lists what the query matches and changes nothing, then with
    /// `--expect-count` and the number it counted: without that option, or when
    /// the query matches another number, nothing is changed. It then lists the
    /// matches and asks, unless `--force`.
    ///
    /// A run takes at most 500 results. A query matching anything the
    /// subcommand does not take (a comment, an attachment, a folder, ...) is
    /// refused whole: say `type = page`. Confluence has no bulk form of these
    /// requests, so pages are changed one at a time; one that fails does not
    /// stop the rest, and the command then exits non-zero.
    ///
    /// Confluence Cloud only.
    Bulk(bulk::BulkCommand),
    /// Lists, reads, sets and deletes Confluence content and space properties.
    ///
    /// Manages JSON properties on a page (`--page`), blog post (`--blog`),
    /// comment (`--comment`) or space (`--space`). Confluence Cloud only.
    Property(property::PropertyCommand),
}

impl ConfluenceCommand {
    /// Executes the Confluence command.
    pub async fn execute(self) -> Result<()> {
        self.instance.apply();
        match self.command {
            ConfluenceSubcommands::Comment(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Read(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Open(cmd) => cmd.execute(),
            ConfluenceSubcommands::Write(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Patch(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Edit(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Search(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Create(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Label(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Attachment(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Delete(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Publish(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Restore(cmd) => cmd.execute().await,
            ConfluenceSubcommands::SetOwner(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Move(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Copy(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Archive(cmd) => cmd.execute().await,
            ConfluenceSubcommands::LongTask(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Status(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Folder(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Whiteboard(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Database(cmd) => cmd.execute().await,
            ConfluenceSubcommands::SmartLink(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Download(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Push(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Children(cmd) => cmd.execute().await,
            ConfluenceSubcommands::History(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Sync(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Compare(cmd) => cmd.execute().await,
            ConfluenceSubcommands::User(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Group(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Space(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Blog(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Watcher(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Restriction(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Access(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Permissions(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Task(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Template(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Views(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Likes(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Stale(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Bulk(cmd) => cmd.execute().await,
            ConfluenceSubcommands::Property(cmd) => cmd.execute().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::{ConfluenceWriteFormat, OutputFormat};

    #[test]
    fn confluence_subcommands_comment_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Comment(comment::CommentCommand {
                command: comment::CommentSubcommands::List(comment::ListCommand {
                    id: "12345".to_string(),
                    blog: false,
                    kind: comment::CommentKindFilter::All,
                    limit: 25,
                    output: OutputFormat::Table,
                    format: None,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Comment(_)));
    }

    #[test]
    fn confluence_subcommands_read_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Read(read::ReadCommand {
                id: "12345".to_string(),
                out_file: None,
                output: None,
                format: read::ConfluenceReadFormat::Jfm,
                version: None,
                web: crate::cli::atlassian::web::WebArgs::default(),
                rendered: false,
                section: crate::cli::atlassian::section::SectionArgs::default(),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Read(_)));
    }

    #[test]
    fn confluence_subcommands_write_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Write(write::WriteCommand {
                message: None,
                id: "12345".to_string(),
                file: None,
                format: ConfluenceWriteFormat::Adf,
                expected_version: None,
                allow_mismatch: false,
                ignore_version: false,
                detach_comments: false,
                unlink_media: false,
                allow_unchanged: false,
                overwrite_editor_draft: false,
                force: false,
                dry_run: false,
                upload_images: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Write(_)));
    }

    #[test]
    fn confluence_subcommands_edit_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Edit(edit::EditCommand {
                message: None,
                id: "12345".to_string(),
                upload_images: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Edit(_)));
    }

    #[test]
    fn confluence_subcommands_search_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Search(search::SearchCommand {
                cql: Some("space = ENG".to_string()),
                space: None,
                title: None,
                text: None,
                types: vec![],
                excerpt: crate::atlassian::confluence_types::SearchExcerpt::Highlight,
                limit: 25,
                output: OutputFormat::Table,
                web: crate::cli::atlassian::web::WebArgs::default(),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Search(_)));
    }

    #[test]
    fn confluence_subcommands_create_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Create(create::CreateCommand {
                file: None,
                format: ConfluenceWriteFormat::Jfm,
                space: Some("ENG".to_string()),
                title: Some("Test".to_string()),
                parent: None,
                private: false,
                root_level: false,
                live: false,
                unlink_media: false,
                dry_run: false,
                template: None,
                vars: vec![],
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Create(_)));
    }

    #[test]
    fn confluence_subcommands_label_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Label(label::LabelCommand {
                command: label::LabelSubcommands::List(label::ListCommand {
                    id: "12345".to_string(),
                    blog: false,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Label(_)));
    }

    #[test]
    fn confluence_subcommands_attachment_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Attachment(attachment::AttachmentCommand {
                command: attachment::AttachmentSubcommands::List(attachment::ListCommand {
                    page_id: "12345".to_string(),
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Attachment(_)));
    }

    #[test]
    fn confluence_subcommands_delete_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Delete(delete::DeleteCommand {
                id: "12345".to_string(),
                force: true,
                dry_run: false,
                purge: false,
                draft: false,
                recursive: false,
                expect_count: None,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Delete(_)));
    }

    #[test]
    fn confluence_subcommands_move_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Move(move_page::MoveCommand {
                id: "12345".to_string(),
                target: "456".to_string(),
                position: move_page::MovePosition::Append,
                allow_cross_space: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Move(_)));
    }

    /// `confluence move --help` shows what a move of a folder or page does: a
    /// longer doc comment on `MoveCommand` would not reach it
    /// (rust-works/jiraiya#495, rust-works/jiraiya#553).
    #[test]
    #[allow(clippy::unwrap_used)] // A missing subcommand should fail the test.
    fn move_long_help_reaches_the_command() {
        use clap::CommandFactory;
        let mut confluence = ConfluenceCommand::command();
        let help = confluence
            .find_subcommand_mut("move")
            .unwrap()
            .render_long_help()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for said in [
            "Moves or reparents a Confluence page or folder",
            "Everything under what moves goes with it.",
            "Blog posts, and content in the trash, cannot be moved or be targets.",
        ] {
            assert!(help.contains(said), "{help}");
        }
    }

    /// Exercises the `Move` dispatch arm in `ConfluenceCommand::execute` with
    /// injected fake credentials so `create_client()` succeeds; the API call
    /// is allowed to fail.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_move_dispatch() {
        // Serialise on the one canonical env mutex (issue #950).
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Move(move_page::MoveCommand {
                id: "12345".to_string(),
                target: "456".to_string(),
                position: move_page::MovePosition::Append,
                allow_cross_space: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    /// Exercises the `Folder` dispatch arm in `ConfluenceCommand::execute`
    /// with fake credentials pointing at a mock site.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_folder_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_folder(&server, "555", "current").await;
        std::env::set_var("ATLASSIAN_INSTANCE_URL", server.uri());
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Folder(folder::FolderCommand {
                command: folder::FolderSubcommands::Get(folder::GetFolderCommand {
                    id: "555".to_string(),
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let result = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[test]
    fn confluence_subcommands_user_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::User(user::UserCommand {
                command: user::UserSubcommands::Search(user::UserSearchCommand {
                    query: "alice".to_string(),
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::User(_)));
    }

    #[test]
    fn confluence_subcommands_space_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Space(space::SpaceCommand {
                command: space::SpaceSubcommands::List(space::ListCommand {
                    keys: vec![],
                    r#type: None,
                    status: None,
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Space(_)));
    }

    #[test]
    fn confluence_subcommands_space_pages_variant() {
        let pages = ConfluenceCommand {
            command: ConfluenceSubcommands::Space(space::SpaceCommand {
                command: space::SpaceSubcommands::Pages(space::PagesCommand {
                    key: "ENG".to_string(),
                    status: None,
                    sort: None,
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let other = ConfluenceCommand {
            command: ConfluenceSubcommands::Read(read::ReadCommand {
                id: "1".to_string(),
                out_file: None,
                output: None,
                format: read::ConfluenceReadFormat::Jfm,
                version: None,
                web: crate::cli::atlassian::web::WebArgs::default(),
                rendered: false,
                section: crate::cli::atlassian::section::SectionArgs::default(),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        // Single `matches!` site exercised against both a matching and
        // non-matching variant so both arms are covered at the same source
        // line (avoids the partial-branch noise of two separate sites).
        for (expected, cmd) in [(true, pages), (false, other)] {
            assert_eq!(
                matches!(cmd.command, ConfluenceSubcommands::Space(_)),
                expected
            );
        }
    }

    /// Exercises the `Space` dispatch arm in `ConfluenceCommand::execute`
    /// with injected fake credentials so `create_client()` succeeds and the
    /// downstream call is reached. The subsequent API call is allowed to
    /// fail — we only care that the dispatch line runs.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_space_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Space(space::SpaceCommand {
                command: space::SpaceSubcommands::List(space::ListCommand {
                    keys: vec![],
                    r#type: None,
                    status: None,
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[test]
    fn confluence_subcommands_children_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Children(children::ChildrenCommand {
                id: Some("12345".to_string()),
                space: None,
                recursive: false,
                max_depth: 0,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Children(_)));
    }

    #[test]
    fn confluence_subcommands_history_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::History(history::HistoryCommand {
                id: "12345".to_string(),
                blog: false,
                since: None,
                limit: 20,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::History(_)));
    }

    /// Exercises the `History` dispatch arm in `ConfluenceCommand::execute`
    /// with injected fake credentials so `create_client()` succeeds and the
    /// downstream call is reached. The subsequent API call is allowed to
    /// fail — we only care that the dispatch line runs.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_history_dispatch() {
        // Serialise on the one canonical env mutex (issue #950).
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::History(history::HistoryCommand {
                id: "12345".to_string(),
                blog: false,
                since: None,
                limit: 20,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    /// Exercises the `Children` dispatch arm in `ConfluenceCommand::execute`
    /// with injected fake credentials so `create_client()` succeeds and the
    /// downstream call is reached. The subsequent API call is allowed to
    /// fail — we only care that the dispatch line runs.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_children_dispatch() {
        // Routes through the crate-wide `AUTH_ENV_MUTEX` so the env-var
        // mutation doesn't race against other Atlassian-touching tests.
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Children(children::ChildrenCommand {
                id: Some("12345".to_string()),
                space: None,
                recursive: false,
                max_depth: 0,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    /// Exercises the `Attachment` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_attachment_dispatch() {
        // Serialise on the one canonical env mutex (issue #950).
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Attachment(attachment::AttachmentCommand {
                command: attachment::AttachmentSubcommands::List(attachment::ListCommand {
                    page_id: "12345".to_string(),
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[test]
    fn confluence_subcommands_download_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Download(download::DownloadCommand {
                id: Some("12345".to_string()),
                blog: false,
                space: None,
                output_dir: std::path::PathBuf::from("."),
                format: download::DownloadFormat::Jfm,
                concurrency: 8,
                max_depth: 0,
                title_filter: None,
                resume: false,
                include_attachments: false,
                on_conflict: download::OnConflict::Backup,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Download(_)));
    }

    #[test]
    fn confluence_subcommands_download_space_variant() {
        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Download(download::DownloadCommand {
                id: None,
                blog: false,
                space: Some("AD".to_string()),
                output_dir: std::path::PathBuf::from("./AD"),
                format: download::DownloadFormat::Jfm,
                concurrency: 8,
                max_depth: 0,
                title_filter: Some("architecture".to_string()),
                resume: false,
                include_attachments: false,
                on_conflict: download::OnConflict::Backup,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, ConfluenceSubcommands::Download(_)));
    }

    /// Exercises the `Compare` dispatch arm in `ConfluenceCommand::execute`
    /// with injected fake credentials so `create_client()` succeeds and the
    /// downstream call is reached. The subsequent API call is allowed to
    /// fail — we only care that the dispatch line runs.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_compare_dispatch() {
        // Serialise on the one canonical env mutex (issue #950).
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Compare(compare::CompareCommandGroup {
                command: compare::CompareSubcommands::Run(compare::CompareCommand {
                    id: "12345".to_string(),
                    blog: false,
                    from: "previous".to_string(),
                    to: "latest".to_string(),
                    detail: compare::DetailArg::Outline,
                    include: "body".to_string(),
                    ignore_whitespace: true,
                    min_change_chars: 0,
                    filter_sections: Vec::new(),
                    budget: 16384,
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    /// Points credentials at a dead address so `cmd.execute()` reaches the
    /// dispatch arm and the subcommand's `create_client()` glue then fails on
    /// transport — the success paths are covered by each subcommand's own
    /// wiremock tests. Sync helpers (the caller holds the env mutex across the
    /// await, so the future must not capture a guard here).
    fn set_dead_credentials() {
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");
    }

    fn clear_credentials_env() {
        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    /// Exercises the `Copy` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_copy_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Copy(copy::CopyCommand {
                id: "12345".to_string(),
                parent: Some("67890".to_string()),
                space: None,
                title: Some("Copy".to_string()),
                recursive: false,
                title_prefix: None,
                title_replace: None,
                include: vec![copy::IncludeItem::Labels],
                no_wait: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    /// Exercises the `Template` dispatch arms in `ConfluenceCommand::execute`:
    /// each template command builds its client and fails on transport.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_template_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let list = ConfluenceCommand {
            command: ConfluenceSubcommands::Template(template::TemplateCommand {
                command: template::TemplateSubcommands::List(template::ListCommand {
                    space: None,
                    blueprints: false,
                    cursor: None,
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let list_err = list.execute().await.err().map(|e| e.to_string());
        let read = ConfluenceCommand {
            command: ConfluenceSubcommands::Template(template::TemplateCommand {
                command: template::TemplateSubcommands::Read(template::ReadCommand {
                    id: "77".to_string(),
                    format: crate::atlassian::confluence_template::TemplateFormat::Jfm,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let read_err = read.execute().await.err().map(|e| e.to_string());

        clear_credentials_env();
        assert_eq!(
            list_err.as_deref(),
            Some("Failed to fetch Confluence content templates")
        );
        assert_eq!(
            read_err.as_deref(),
            Some("Failed to fetch the Confluence template")
        );
    }

    /// Exercises the `LongTask` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_long_task_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::LongTask(long_task::LongTaskCommand {
                command: long_task::LongTaskSubcommands::Status(long_task::StatusCommand {
                    task_id: "777".to_string(),
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    /// Exercises the `Blog` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_blog_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Blog(blog::BlogCommand {
                command: blog::BlogSubcommands::Delete(blog::DeleteBlogCommand {
                    id: "777".to_string(),
                    force: true,
                    dry_run: false,
                    purge: false,
                    draft: false,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        // The dead site fails the request for the blog post it names.
        let err = cmd.execute().await.err();
        assert!(err.is_some_and(|e| format!("{e:#}").contains("777")));

        clear_credentials_env();
    }

    /// Exercises the `Watcher` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_watcher_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Watcher(watcher::WatcherCommand {
                command: watcher::WatcherSubcommands::Status(watcher::WatchArgs {
                    id: Some("12345".to_string()),
                    space: None,
                    label: None,
                    account_id: None,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    /// Exercises the `Publish` and `Restore` dispatch arms in
    /// `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_publish_and_restore_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        for command in [
            ConfluenceSubcommands::Publish(publish::PublishCommand {
                id: "12345".to_string(),
                force: true,
                dry_run: false,
            }),
            ConfluenceSubcommands::Restore(restore::RestoreCommand {
                id: "12345".to_string(),
                version: None,
                message: None,
                restore_title: false,
                detach_comments: false,
                overwrite_editor_draft: false,
                force: true,
                dry_run: false,
            }),
        ] {
            let cmd = ConfluenceCommand {
                command,
                instance: crate::cli::atlassian::InstanceArg::default(),
            };
            assert!(cmd.execute().await.is_err());
        }

        clear_credentials_env();
    }

    /// Exercises the `Restriction` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_restriction_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Restriction(restriction::RestrictionCommand {
                command: restriction::RestrictionSubcommands::Get(restriction::GetCommand {
                    id: "12345".to_string(),
                    inherited: false,
                    include_email: false,
                    output: crate::cli::atlassian::format::OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    /// Exercises the `Access` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_access_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Access(access::AccessCommand {
                command: access::AccessSubcommands::Get(access::GetCommand {
                    id: "12345".to_string(),
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let err = cmd.execute().await.err().map(|e| e.to_string());

        clear_credentials_env();
        assert_eq!(
            err.as_deref(),
            Some("Failed to read the general access of content 12345")
        );
    }

    /// Exercises the `Group` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_group_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Group(group::GroupCommand {
                command: group::GroupSubcommands::Search(group::GroupSearchCommand {
                    query: Some("devs".to_string()),
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    /// Exercises the `Task` dispatch arm in `ConfluenceCommand::execute`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn confluence_command_execute_task_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_dead_credentials();

        let cmd = ConfluenceCommand {
            command: ConfluenceSubcommands::Task(task::TaskCommand {
                command: task::TaskSubcommands::Get(task::GetCommand {
                    id: "12345".to_string(),
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        let _ = cmd.execute().await;

        clear_credentials_env();
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn patch_runs_through_the_command() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use crate::test_support::{mount_sectioned_content, put_bodies};
        use clap::Parser;
        let server = wiremock::MockServer::start().await;
        mount_sectioned_content(
            &server,
            crate::atlassian::confluence_types::ConfluenceContentType::Page,
            "12345",
        )
        .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = ConfluenceCommand::try_parse_from([
            "confluence",
            "patch",
            "12345",
            "--find",
            "Run",
            "--replace",
            "Start",
            "--force",
        ])
        .unwrap();
        cmd.execute().await.unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn confluence_command_execute_page_analytics_dispatch() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/wiki/rest/api/analytics/content/12345/views",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 0})),
        )
        .expect(1)
        .mount(&server)
        .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for args in [
            ["confluence", "views", "12345"].as_slice(),
            ["confluence", "stale"].as_slice(),
        ] {
            let cmd = ConfluenceCommand::try_parse_from(args).unwrap();
            cmd.execute().await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn confluence_command_execute_bulk_dispatch() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/rest/api/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"content": {"id": "1", "type": "page", "title": "T"}}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let args = ["confluence", "bulk", "watch", "--cql", "x", "--dry-run"];
        let cmd = ConfluenceCommand::try_parse_from(args).unwrap();
        cmd.execute().await.unwrap();
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn patch_takes_a_pages_url() {
        use clap::Parser;
        let cmd = ConfluenceCommand::try_parse_from([
            "confluence",
            "patch",
            "https://example.atlassian.net/wiki/spaces/S/pages/12/T",
            "--find",
            "a",
            "--replace",
            "b",
        ])
        .unwrap();
        crate::cli::atlassian::pasted_url::take_parsed_urls();
        assert!(matches!(cmd.command, ConfluenceSubcommands::Patch(patch) if patch.id == "12"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn confluence_command_execute_push_dispatch() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": "100", "key": "ENG", "name": "Eng"}]}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("index.md"), "# Root\n\nBody.\n").unwrap();

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = ConfluenceCommand::try_parse_from([
            "confluence",
            "push",
            dir.path().to_str().unwrap(),
            "--space",
            "ENG",
            "--dry-run",
        ])
        .unwrap();
        cmd.execute().await.unwrap();
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn push_takes_space_and_parent_urls() {
        use clap::Parser;
        let cmd = ConfluenceCommand::try_parse_from([
            "confluence",
            "push",
            "docs",
            "--space",
            "https://example.atlassian.net/wiki/spaces/ENG/overview",
            "--parent",
            "https://example.atlassian.net/wiki/spaces/ENG/pages/42/Parent",
        ])
        .unwrap();
        crate::cli::atlassian::pasted_url::take_parsed_urls();
        assert!(
            matches!(cmd.command, ConfluenceSubcommands::Push(push) if push.space.as_deref() == Some("ENG") && push.parent.as_deref() == Some("42"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used, clippy::await_holding_lock)]
    async fn property_runs_through_the_command() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use clap::Parser;

        let server = wiremock::MockServer::start().await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/properties",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "11",
                        "key": "app.k",
                        "value": {"v": 1},
                        "version": {"number": 1}
                    }]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/properties/11",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "11",
                    "key": "app.k",
                    "value": {"v": 2},
                    "version": {"number": 2}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/properties/11",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        for args in [
            vec!["confluence", "property", "list", "--page", "100"],
            vec!["confluence", "property", "get", "--page", "100", "app.k"],
            vec![
                "confluence",
                "property",
                "set",
                "--page",
                "100",
                "app.k",
                "--value",
                r#"{"v":2}"#,
            ],
            vec![
                "confluence",
                "property",
                "delete",
                "--page",
                "100",
                "app.k",
                "--force",
            ],
        ] {
            let cmd = ConfluenceCommand::try_parse_from(args).unwrap();
            cmd.execute().await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn confluence_command_execute_content_item_dispatches() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;
        let server = wiremock::MockServer::start().await;
        for (collection, kind, id) in [
            ("whiteboards", "whiteboard", "701"),
            ("databases", "database", "702"),
            ("embeds", "embed", "703"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/{collection}/{id}"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": id, "type": kind, "title": "Demo", "status": "trashed", "spaceId": ""
                    }),
                ))
                .mount(&server)
                .await;
        }

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for args in [
            ["confluence", "whiteboard", "get", "701", "-o", "json"],
            ["confluence", "database", "get", "702", "-o", "json"],
            ["confluence", "smart-link", "get", "703", "-o", "json"],
            ["confluence", "embed", "get", "703", "-o", "json"],
        ] {
            ConfluenceCommand::try_parse_from(args)
                .unwrap()
                .execute()
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::await_holding_lock)]
    async fn confluence_command_execute_likes_dispatch() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/42/likes/count",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 0})),
            )
            .mount(&server)
            .await;

        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        ConfluenceCommand::try_parse_from(["confluence", "likes", "42", "-o", "json"])
            .unwrap()
            .execute()
            .await
            .unwrap();
    }
}
