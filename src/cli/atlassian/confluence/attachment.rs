//! CLI commands for managing Confluence page attachments.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::{ConfluenceApi, ContentRemoval, ATTACHMENTS_CLI};
use crate::atlassian::confluence_types::{ConfluenceAttachment, ConfluenceAttachmentPage};
use crate::atlassian::media_embed::confluence_jfm;
use crate::atlassian::recheck::recheck_attachment_removal;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::download::{ensure_nothing_overwritten, save_download};
use crate::utils::path::attachment_filename;
use crate::utils::terminal::{self, safe_println, safe_writeln};

/// Manages attachments on Confluence pages.
#[derive(Parser)]
pub struct AttachmentCommand {
    /// The attachment subcommand to execute.
    #[command(subcommand)]
    pub command: AttachmentSubcommands,
}

/// Attachment subcommands.
#[derive(Subcommand)]
pub enum AttachmentSubcommands {
    /// Uploads a file as an attachment to a Confluence page (mirrors the `confluence_attachment_upload` MCP tool).
    ///
    /// To embed an uploaded image or video in a page's JFM body, use its media
    /// `file_id` (printed on Cloud, or from `attachment list <page-id> -o yaml`)
    /// with `collection=contentId-<page-id>`:
    /// `![alt](){type=file id=<file_id> collection=contentId-<page-id>}`.
    Upload(UploadCommand),
    /// Uploads a new binary version of an existing attachment (mirrors the `confluence_attachment_update` MCP tool).
    ///
    /// An attachment in the trash is refused, with nothing uploaded: Confluence
    /// would leave it there and add the file as a new attachment. Restore it
    /// first (with its page, if that is in the trash too), or add the file to a
    /// page that is not in the trash with `attachment upload`.
    Update(UpdateCommand),
    /// Lists attachments on a Confluence page (mirrors the `confluence_attachment_list` MCP tool).
    List(ListCommand),
    /// Downloads an attachment binary by ID (mirrors the `confluence_attachment_download` MCP tool).
    Download(DownloadCommand),
    /// Deletes an attachment by ID (mirrors the `confluence_attachment_delete` MCP tool).
    Delete(DeleteCommand),
    /// Restores a trashed attachment by ID (mirrors the `confluence_attachment_restore` MCP tool).
    ///
    /// An attachment that is not in the trash is refused, as is one whose
    /// filename another current attachment on the same content has taken since
    /// (ignoring case).
    Restore(RestoreCommand),
}

impl AttachmentCommand {
    /// Executes the attachment command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            AttachmentSubcommands::Upload(cmd) => cmd.execute().await,
            AttachmentSubcommands::Update(cmd) => cmd.execute().await,
            AttachmentSubcommands::List(cmd) => cmd.execute().await,
            AttachmentSubcommands::Download(cmd) => cmd.execute().await,
            AttachmentSubcommands::Delete(cmd) => cmd.execute().await,
            AttachmentSubcommands::Restore(cmd) => cmd.execute().await,
        }
    }
}

/// Uploads a new binary version of an existing attachment.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub page_id: String,

    /// Attachment ID to update (from `attachment list`).
    pub attachment_id: String,

    /// Path to the local file whose contents become the new version.
    pub file: PathBuf,

    /// Renames the attachment. Without it the attachment keeps its current name.
    #[arg(long)]
    pub filename: Option<String>,

    /// Comment recorded with the new version, shown as the attachment's
    /// description. Without it the current one is kept; `""` clears it.
    #[arg(long)]
    pub comment: Option<String>,

    /// Marks the new version as a minor edit.
    #[arg(long)]
    pub minor_edit: bool,
}

impl UpdateCommand {
    /// Executes the update command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let attachment = api
            .update_attachment(
                &self.page_id,
                &self.attachment_id,
                &self.file,
                self.filename.as_deref(),
                self.comment.as_deref(),
                self.minor_edit,
            )
            .await?;
        safe_println!(
            "Updated attachment {} on page {} to version {}.",
            attachment.id,
            self.page_id,
            attachment
                .version
                .map_or("?".to_string(), |v| v.to_string()),
        );
        Ok(())
    }
}

/// Uploads a file as an attachment to a Confluence page.
#[derive(Parser)]
pub struct UploadCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub page_id: String,

    /// Path to the local file to upload.
    pub file: PathBuf,

    /// Override the filename used in Confluence (defaults to the local basename).
    /// A name the page already has, in any case, is refused: use `attachment
    /// update` to add a version.
    #[arg(long)]
    pub filename: Option<String>,

    /// Optional version comment recorded with the upload.
    #[arg(long)]
    pub comment: Option<String>,

    /// Marks the upload as a minor edit.
    #[arg(long)]
    pub minor_edit: bool,
}

impl UploadCommand {
    /// Executes the upload command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_upload(
            &api,
            &self.page_id,
            &self.file,
            self.filename.as_deref(),
            self.comment.as_deref(),
            self.minor_edit,
        )
        .await
    }
}

/// Uploads a file to a page and prints the resulting attachment.
async fn run_upload(
    api: &ConfluenceApi,
    page_id: &str,
    file: &std::path::Path,
    filename: Option<&str>,
    comment: Option<&str>,
    minor_edit: bool,
) -> Result<()> {
    let uploaded = api
        .upload_attachment(page_id, file, filename, comment, minor_edit)
        .await;
    let attachment = api
        .hint_page_or_blog_post(uploaded, page_id, ATTACHMENTS_CLI)
        .await?;
    print_upload_confirmation(&attachment, page_id);
    if let Some(jfm) = confluence_jfm(&attachment, page_id) {
        safe_println!("  jfm: {}", terminal::line(&jfm));
    }
    Ok(())
}

/// Formats the confirmation line printed after a successful upload.
///
/// Includes `file_id=...` when Confluence returns the media UUID so users can
/// embed the attachment in JFM without a separate `attachment list -o yaml`.
fn format_upload_confirmation(attachment: &ConfluenceAttachment, page_id: &str) -> String {
    let title = terminal::line(&attachment.title);
    match attachment.file_id.as_deref().filter(|id| !id.is_empty()) {
        Some(file_id) => format!(
            "Uploaded {title} (id={}, file_id={file_id}) to page {page_id}.",
            attachment.id,
        ),
        None => format!("Uploaded {title} (id={}) to page {page_id}.", attachment.id),
    }
}

/// Prints confirmation after a successful upload.
fn print_upload_confirmation(attachment: &ConfluenceAttachment, page_id: &str) {
    safe_println!("{}", format_upload_confirmation(attachment, page_id));
}

/// Lists attachments on a Confluence page.
#[derive(Parser)]
pub struct ListCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub page_id: String,

    /// Pagination cursor (returned as `next_cursor` from a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of attachments to return per page (1-250), 0 for every
    /// attachment.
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
        let api = ConfluenceApi::new(client);
        run_list(
            &api,
            &self.page_id,
            self.cursor.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Fetches and displays a page of attachments.
async fn run_list(
    api: &ConfluenceApi,
    page_id: &str,
    cursor: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let listed = api.list_attachments(page_id, cursor, limit).await;
    let page = api
        .hint_page_or_blog_post(listed, page_id, ATTACHMENTS_CLI)
        .await?;
    display_attachments(&page, output)
}

/// Formats and displays attachments in the requested output format.
fn display_attachments(page: &ConfluenceAttachmentPage, output: &OutputFormat) -> Result<()> {
    print_listing(page, output, || attachments_listing(page))
}

/// A page of attachments as a listing, with their sizes in bytes.
fn attachments_listing(page: &ConfluenceAttachmentPage) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TITLE"),
        Column::new("MEDIA-TYPE"),
        Column::new("SIZE").right().min_width(10),
    ];
    let rows = page.results.iter().map(|a| {
        vec![
            Cell::new(&a.id),
            Cell::new(&a.title),
            Cell::optional(a.media_type.as_deref()),
            Cell::optional(a.file_size.map(|s| s.to_string())),
        ]
    });
    let next = page.next_cursor.as_ref();
    Listing::new(Table::new(columns).full_rule().rows(rows))
        .empty_text("No attachments found.")
        .maybe_note(next.map(|cursor| format!("Next page: --cursor {cursor}")))
}

/// Downloads an attachment binary by ID.
#[derive(Parser)]
pub struct DownloadCommand {
    /// Attachment ID (from `attachment list`).
    pub attachment_id: String,

    /// Destination path. If omitted, the file is written to the attachment's
    /// filename in the current directory. If this names an existing
    /// directory, the file is written inside it under the attachment's
    /// filename. An existing file is not replaced without `--overwrite`.
    #[arg(long = "out-file", value_name = "PATH")]
    pub out_file: Option<PathBuf>,

    /// Deprecated: use `--out-file` instead.
    #[arg(long = "output", hide = true)]
    pub output: Option<PathBuf>,

    /// Replaces the destination file if it already exists.
    #[arg(long)]
    pub overwrite: bool,
}

impl DownloadCommand {
    /// Executes the download command.
    pub async fn execute(mut self) -> Result<()> {
        if let Some(output) = self.output.take() {
            eprintln!("warning: --output is deprecated; use --out-file instead");
            self.out_file = Some(output);
        }

        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_download(
            &api,
            &self.attachment_id,
            self.out_file.as_deref(),
            self.overwrite,
        )
        .await
    }
}

/// Downloads an attachment to disk and prints a confirmation.
async fn run_download(
    api: &ConfluenceApi,
    attachment_id: &str,
    output: Option<&Path>,
    overwrite: bool,
) -> Result<()> {
    let attachment = api.get_attachment(attachment_id).await?;
    let path = resolve_output_path(output, &attachment.title, &attachment.id);
    if !overwrite {
        ensure_nothing_overwritten(std::slice::from_ref(&path))?;
    }
    let bytes = api.download_attachment_bytes(&attachment).await?;
    save_download(&path, &bytes, overwrite)?;
    safe_println!(
        "Downloaded {} ({} bytes) to {}.",
        terminal::line(&attachment.title),
        bytes.len(),
        terminal::line(&path.display().to_string())
    );
    Ok(())
}

/// Resolves the on-disk destination for a downloaded attachment.
///
/// An explicit `--out-file` that points at an existing directory is joined
/// with the attachment's title; otherwise it is used verbatim. With no
/// `--out-file`, the attachment's title is written to the current directory.
/// The title is remote-controlled, so it is sanitized to its final path
/// component (falling back to the attachment ID) before use.
fn resolve_output_path(output: Option<&Path>, title: &str, attachment_id: &str) -> PathBuf {
    match output {
        Some(p) if p.is_dir() => p.join(attachment_filename(title, attachment_id)),
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(attachment_filename(title, attachment_id)),
    }
}

/// Deletes an attachment by ID.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Attachment ID.
    pub attachment_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it, and fails for an
    /// attachment already in the trash unless `--purge` is given. Reads the
    /// attachment to name it and check its status.
    #[arg(long)]
    pub dry_run: bool,

    /// Deletes the attachment permanently (requires space admin): one not yet
    /// in the trash is moved there, then purged. An attachment already in the
    /// trash is refused without this flag.
    #[arg(long)]
    pub purge: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &instance_url, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit API, instance URL, and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("attachment ID", &self.attachment_id)?;
        // What the question was asked about, when one was asked.
        let mut asked = None;
        if !self.force || self.dry_run {
            // Read the attachment first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490). One the
            // delete would refuse is refused before the question
            // (rust-works/jiraiya#494).
            let target = api.attachment_delete_target(&self.attachment_id).await?;
            let removal = ContentRemoval::plan_attachment(
                &self.attachment_id,
                target.status.as_deref(),
                self.purge,
            )
            .map_err(|refusal| {
                if self.dry_run {
                    refusal.context(format!("Deleting {} would be refused", target.name))
                } else {
                    refusal
                }
            })?;
            let (prompt, dry_run_message) = delete_messages(&target.name, removal);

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
                GuardOutcome::Proceed => asked = Some((removal, target)),
            }
        }

        // The attachment is read again, so a change while the question waited
        // is caught, and what this read plans is sent. Under `--force` it is
        // the first read.
        let removal = match &asked {
            Some((removal, target)) => {
                recheck_attachment_removal(api, &self.attachment_id, *removal, target).await?
            }
            None => {
                api.plan_attachment_removal(&self.attachment_id, self.purge)
                    .await?
            }
        };
        api.send_attachment_removal(&self.attachment_id, removal)
            .await?;
        safe_writeln!(
            writer,
            "Deleted attachment {} from {}.",
            self.attachment_id,
            instance_url
        )?;

        Ok(())
    }
}

/// The confirmation question and the dry-run line for `removal` of the
/// attachment `name` names: each says what the delete will do.
fn delete_messages(name: &str, removal: ContentRemoval) -> (String, String) {
    let (question, dry_run) = match removal {
        ContentRemoval::TrashThenPurge => (
            format!(
                "Delete {name} permanently? It is moved to the trash, then purged, and cannot be \
                 restored."
            ),
            format!("Would delete {name} permanently: move it to the trash, then purge it."),
        ),
        ContentRemoval::Purge => (
            format!("Permanently purge trashed {name}?"),
            format!("Would permanently purge trashed {name}."),
        ),
        // An attachment is never discarded: [`ContentRemoval::plan_attachment`]
        // gives the other two or this.
        ContentRemoval::Trash | ContentRemoval::Discard => {
            (format!("Delete {name}?"), format!("Would delete {name}."))
        }
    };
    (format!("{question} [y/N] "), dry_run)
}

/// Restores a trashed attachment by ID.
#[derive(Parser)]
pub struct RestoreCommand {
    /// Attachment ID of an attachment in the trash.
    pub attachment_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Shows what would be sent without restoring. Makes the restore's checks:
    /// reads the attachment and checks for a filename clash on its owning
    /// content.
    #[arg(long)]
    pub dry_run: bool,
}

impl RestoreCommand {
    /// Executes the restore command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &instance_url, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit API, instance URL, and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let id = &self.attachment_id;
        path_segment("attachment ID", id)?;
        if !self.force || self.dry_run {
            let restore = api.plan_attachment_restore(id).await.map_err(|e| {
                if self.dry_run {
                    e.context(format!("Restoring attachment {id} would be refused"))
                } else {
                    e
                }
            })?;
            let title = terminal::line(&restore.attachment.title);
            let on = restore
                .holder
                .as_deref()
                .map(|holder| format!(" on {holder}"))
                .unwrap_or_default();
            let body = terminal::json(&serde_json::to_string_pretty(&restore.body())?);
            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &format!("Restore attachment {id} ({title}{on}) from the trash? [y/N] "),
                    dry_run_message: &format!(
                        "Would restore attachment {id} ({title}{on}) from the trash.\n\nPUT {}\n{body}",
                        restore.path()
                    ),
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;
            if outcome != GuardOutcome::Proceed {
                return Ok(());
            }
        }

        // The attachment is read again just before the restore, so one restored
        // while the question waited is not sent a second request.
        let attachment = api.restore_attachment(id).await?;
        let title = terminal::line(&attachment.title);
        safe_writeln!(
            writer,
            "Restored attachment {id} ({title}) from the trash on {instance_url}."
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::Columnar;
    use std::io::Cursor;

    fn sample_attachment(id: &str, title: &str) -> ConfluenceAttachment {
        ConfluenceAttachment {
            id: id.to_string(),
            title: title.to_string(),
            media_type: Some("text/plain".to_string()),
            file_size: Some(42),
            download_url: Some("/dl".to_string()),
            version: Some(1),
            page_id: Some("12345".to_string()),
            file_id: Some("f-1".to_string()),
        }
    }

    fn sample_page(
        items: Vec<ConfluenceAttachment>,
        cursor: Option<&str>,
    ) -> ConfluenceAttachmentPage {
        ConfluenceAttachmentPage {
            results: items,
            next_cursor: cursor.map(str::to_string),
        }
    }

    // ── AttachmentCommand variants ────────────────────────────────

    #[test]
    fn attachment_subcommands_upload_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Upload(UploadCommand {
                page_id: "12345".to_string(),
                file: PathBuf::from("/tmp/x"),
                filename: None,
                comment: None,
                minor_edit: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Upload(_)));
    }

    #[test]
    fn attachment_subcommands_list_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::List(ListCommand {
                page_id: "12345".to_string(),
                cursor: None,
                limit: 25,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::List(_)));
    }

    #[test]
    fn attachment_subcommands_download_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Download(DownloadCommand {
                attachment_id: "att-1".to_string(),
                out_file: None,
                output: None,
                overwrite: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Download(_)));
    }

    #[test]
    fn attachment_subcommands_delete_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Delete(DeleteCommand {
                attachment_id: "att-1".to_string(),
                force: true,
                dry_run: false,
                purge: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Delete(_)));
    }

    // ── display_attachments ────────────────────────────────────────

    #[test]
    fn display_attachments_table() {
        let page = sample_page(vec![sample_attachment("a", "x.txt")], None);
        assert!(display_attachments(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn display_attachments_json() {
        let page = sample_page(vec![sample_attachment("a", "x.txt")], None);
        assert!(display_attachments(&page, &OutputFormat::Json).is_ok());
    }

    #[test]
    fn display_attachments_yaml() {
        let page = sample_page(vec![sample_attachment("a", "x.txt")], None);
        assert!(display_attachments(&page, &OutputFormat::Yaml).is_ok());
    }

    #[test]
    fn display_attachments_empty_table() {
        let page = sample_page(vec![], None);
        assert!(display_attachments(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn attachments_listing_orders_its_columns_and_notes_the_cursor() {
        let mut bare = sample_attachment("b", "y.bin");
        bare.media_type = None;
        bare.file_size = None;
        let page = sample_page(vec![sample_attachment("a", "x.txt"), bare], Some("NEXT"));
        let listing = attachments_listing(&page);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",TITLE,MEDIA-TYPE,SIZE\r\na,x.txt,text/plain,42\r\nb,y.bin,,\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "ID  TITLE  MEDIA-TYPE        SIZE\n\
             --  -----  ----------  ----------\n\
             a   x.txt  text/plain          42\n\
             b   y.bin  -                    -\n\
             \nNext page: --cursor NEXT\n"
        );
    }

    // ── delete_messages ────────────────────────────────────────────

    /// rust-works/jiraiya#560: each plan says what it will do.
    #[test]
    fn the_question_and_dry_run_say_what_the_delete_will_do() {
        const NAME: &str = "attachment att-1 (a.png on page 1)";
        for (removal, question, dry_run) in [
            (
                ContentRemoval::Trash,
                "Delete attachment att-1 (a.png on page 1)? [y/N] ",
                "Would delete attachment att-1 (a.png on page 1).",
            ),
            (
                ContentRemoval::TrashThenPurge,
                "Delete attachment att-1 (a.png on page 1) permanently? It is moved to the \
                 trash, then purged, and cannot be restored. [y/N] ",
                "Would delete attachment att-1 (a.png on page 1) permanently: move it to the \
                 trash, then purge it.",
            ),
            (
                ContentRemoval::Purge,
                "Permanently purge trashed attachment att-1 (a.png on page 1)? [y/N] ",
                "Would permanently purge trashed attachment att-1 (a.png on page 1).",
            ),
        ] {
            assert_eq!(
                delete_messages(NAME, removal),
                (question.to_string(), dry_run.to_string()),
                "{removal:?}"
            );
        }
    }

    // ── run_upload (wiremock) ─────────────────────────────────

    #[tokio::test]
    async fn list_and_upload_of_a_folders_id_say_it_holds_no_attachments() {
        use crate::test_support::{assert_looked_up_as_folder, mount_read_as_folder};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello.txt");
        tokio::fs::write(&file, b"hi").await.unwrap();
        for upload in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_folder(&server, "777").await;
            let api = ConfluenceApi::new(
                crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                    .unwrap(),
            );
            let result = if upload {
                run_upload(&api, "777", &file, None, None, false).await
            } else {
                run_list(&api, "777", None, 25, &OutputFormat::Table).await
            };
            let err = result.unwrap_err();
            assert_eq!(
                err.to_string(),
                "777 is a folder, not a page or blog post: a folder holds no attachments \
                 (`confluence folder get` shows it)"
            );
            // Nothing is uploaded, and neither type is asked for twice.
            assert_looked_up_as_folder(&server, "777", 1).await;
            assert_eq!(server.received_requests().await.unwrap().len(), 4);
        }
    }

    #[tokio::test]
    async fn run_upload_success() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-1", "title": "hello.txt"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        tokio::fs::write(&path, b"hi").await.unwrap();

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_upload(&api, "12345", &path, None, None, false)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_download_keeps_an_existing_file_unless_overwrite_is_passed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "mine.txt", "downloadLink": "/download/mine.txt"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/download/mine.txt"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("theirs"))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mine.txt");
        std::fs::write(&path, "mine").unwrap();

        // Named directly, or by the directory it is in.
        for out in [path.as_path(), dir.path()] {
            let error = run_download(&api, "att-1", Some(out), false)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("--overwrite"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
        }

        run_download(&api, "att-1", Some(&path), true)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
    }

    // ── run_list (wiremock) ───────────────────────────────────

    #[tokio::test]
    async fn run_list_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "a", "title": "x.txt", "mediaType": "text/plain", "fileSize": 1}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_list(&api, "12345", None, 25, &OutputFormat::Table)
            .await
            .is_ok());
    }

    // ── resolve_output_path ───────────────────────────────────────

    #[test]
    fn resolve_output_path_defaults_to_title_in_cwd() {
        assert_eq!(
            resolve_output_path(None, "diagram.png", "att-1"),
            PathBuf::from("diagram.png")
        );
    }

    #[test]
    fn resolve_output_path_explicit_file() {
        assert_eq!(
            resolve_output_path(Some(Path::new("/tmp/out.png")), "diagram.png", "att-1"),
            PathBuf::from("/tmp/out.png")
        );
    }

    #[test]
    fn resolve_output_path_existing_dir_joins_title() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_output_path(Some(dir.path()), "diagram.png", "att-1"),
            dir.path().join("diagram.png")
        );
    }

    #[test]
    fn resolve_output_path_sanitizes_traversal_title_in_cwd() {
        assert_eq!(
            resolve_output_path(None, "../../evil.txt", "att-1"),
            PathBuf::from("evil.txt")
        );
    }

    #[test]
    fn resolve_output_path_existing_dir_sanitizes_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_output_path(Some(dir.path()), "../x.png", "att-1"),
            dir.path().join("x.png")
        );
    }

    #[test]
    fn resolve_output_path_dotdot_title_falls_back_to_id() {
        assert_eq!(
            resolve_output_path(None, "..", "att-1"),
            PathBuf::from("attachment-att-1")
        );
    }

    // ── run_download (wiremock) ───────────────────────────────────

    #[tokio::test]
    async fn run_download_writes_file() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "notes.txt",
                    "downloadLink": "/download/attachments/12345/notes.txt"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/notes.txt",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("downloaded.txt");
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_download(&api, "att-1", Some(&out), false).await.is_ok());
        assert_eq!(std::fs::read(&out).unwrap(), b"hello");
    }

    // ── *Command::execute (env-mutex serialised) ──────────────────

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

    // Serialise on the one canonical env mutex (issue #950) — an independent
    // lock over the same process-global `ATLASSIAN_*` vars provides no mutual
    // exclusion against the other Atlassian credential tests.
    use crate::atlassian::auth::test_util::AUTH_ENV_MUTEX as ENV_MUTEX;

    #[tokio::test(flavor = "current_thread")]
    async fn upload_command_execute_runs_through_dispatch() {
        let _lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-1", "title": "x.txt"}]
                })),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        tokio::fs::write(&path, b"hi").await.unwrap();

        set_atlassian_env(&server.uri());
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Upload(UploadCommand {
                page_id: "12345".to_string(),
                file: path,
                filename: None,
                comment: Some("v1".to_string()),
                minor_edit: true,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn update_command_execute_runs_through_dispatch() {
        let _lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/child/attachment/att-1/data",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "x.txt", "version": {"number": 2}
                })),
            )
            .mount(&server)
            .await;

        crate::test_support::mount_attachment_on_page(&server, "att-1", "12345", "x.txt").await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        tokio::fs::write(&path, b"hi again").await.unwrap();

        set_atlassian_env(&server.uri());
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Update(UpdateCommand {
                page_id: "12345".to_string(),
                attachment_id: "att-1".to_string(),
                file: path,
                filename: None,
                comment: Some("v2".to_string()),
                minor_edit: true,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_command_execute_runs_through_dispatch() {
        let _lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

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
            .mount(&server)
            .await;

        set_atlassian_env(&server.uri());
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::List(ListCommand {
                page_id: "12345".to_string(),
                cursor: Some("opaque".to_string()),
                limit: 5,
                output: OutputFormat::Json,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn download_command_execute_runs_through_dispatch() {
        let _lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1",
                    "title": "x.txt",
                    "downloadLink": "/download/attachments/12345/x.txt"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/x.txt",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"hi".to_vec()))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.txt");
        set_atlassian_env(&server.uri());
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Download(DownloadCommand {
                attachment_id: "att-1".to_string(),
                out_file: Some(out.clone()),
                output: None,
                overwrite: false,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read(&out).unwrap(), b"hi");
    }

    #[tokio::test]
    async fn download_execute_folds_deprecated_output_flag() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        // The deprecated `--output` (file destination) is folded into
        // `out_file` with a warning before the credential-less client is built.
        let cmd = DownloadCommand {
            attachment_id: "att-1".to_string(),
            out_file: None,
            output: Some(std::path::PathBuf::from("diagram.png")),
            overwrite: false,
        };
        assert!(cmd.execute().await.is_err());
    }

    // ── DeleteCommand::execute_with_io (wiremock, injected IO) ────

    fn delete_test_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        ConfluenceApi::new(client)
    }

    /// Answers the read of attachment att-1, `a.png` on page 12345, that a
    /// delete's prompt and dry run make (rust-works/jiraiya#490).
    async fn mount_attachment(server: &wiremock::MockServer) {
        crate::test_support::mount_delete_target(
            server,
            "/wiki/api/v2/attachments/att-1",
            serde_json::json!({"id": "att-1", "title": "a.png", "pageId": "12345"}),
        )
        .await;
    }

    /// [`mount_attachment`] in `status`, answering `times` reads.
    async fn mount_attachment_in(server: &wiremock::MockServer, status: &str, times: u64) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "title": "a.png", "pageId": "12345", "status": status
                })),
            )
            .up_to_n_times(times)
            .mount(server)
            .await;
    }

    /// A delete of att-1 with the given flags.
    fn delete_att(force: bool, dry_run: bool, purge: bool) -> DeleteCommand {
        DeleteCommand {
            attachment_id: "att-1".to_string(),
            force,
            dry_run,
            purge,
        }
    }

    const TRASHED_REFUSAL: &str = "Attachment att-1 is already in the trash; pass --purge (MCP: \
                                   `purge`) to delete it permanently";

    /// rust-works/jiraiya#494: the dry run of a trashed attachment says the
    /// delete would be refused, with `--force` or without.
    #[tokio::test]
    async fn delete_dry_run_of_a_trashed_attachment_says_it_would_be_refused() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", u64::MAX).await;

        for force in [false, true] {
            let cmd = delete_att(force, true, false);
            let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
            let err = result.unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "Deleting attachment att-1 (a.png on page 12345) would be refused: \
                     {TRASHED_REFUSAL}"
                )
            );
            assert!(out.is_empty(), "{out}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Nothing is asked about a trashed attachment, and `--force` refuses it
    /// too: neither reports a delete.
    #[tokio::test]
    async fn delete_of_a_trashed_attachment_is_refused_asked_or_forced() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", u64::MAX).await;

        for force in [false, true] {
            let cmd = delete_att(force, false, false);
            let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
            assert_eq!(result.unwrap_err().to_string(), TRASHED_REFUSAL);
            assert!(out.is_empty(), "{out}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The status is read again after the answer.
    #[tokio::test]
    async fn delete_of_an_attachment_trashed_while_asked_is_refused() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "current", 1).await;
        mount_attachment_in(&server, "trashed", u64::MAX).await;

        let cmd = delete_att(false, false, false);
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        assert_eq!(result.unwrap_err().to_string(), TRASHED_REFUSAL);
        assert_eq!(out, "Delete attachment att-1 (a.png on page 12345)? [y/N] ");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A purge asked about a trashed attachment does not go ahead once it has
    /// been restored.
    #[tokio::test]
    async fn delete_with_purge_of_an_attachment_restored_while_asked_is_refused() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", 1).await;
        mount_attachment_in(&server, "current", u64::MAX).await;

        let cmd = delete_att(false, false, true);
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Attachment att-1 changed while you were asked, so nothing was deleted: it is no \
             longer in the trash. Run the command again"
        );
        assert_eq!(
            out,
            "Permanently purge trashed attachment att-1 (a.png on page 12345)? [y/N] "
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Nothing is read between the check of the answer and the purge, so a
    /// later restore cannot turn it into a trash and purge.
    #[tokio::test]
    async fn delete_with_purge_of_a_trashed_attachment_reads_once_after_the_answer() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", 2).await;
        mount_attachment_in(&server, "current", u64::MAX).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let cmd = delete_att(false, false, true);
        let (result, _out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        assert!(result.is_ok(), "{result:?}");
        let sent: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| (r.method.to_string(), r.url.query().map(str::to_string)))
            .collect();
        let read = ("GET".to_string(), None);
        assert_eq!(
            sent,
            [
                read.clone(),
                read,
                ("DELETE".to_string(), Some("purge=true".to_string()))
            ]
        );
    }

    /// One that cannot be read again after the answer is not purged either.
    #[tokio::test]
    async fn delete_with_purge_of_an_attachment_gone_while_asked_is_refused() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", 1).await;

        let cmd = delete_att(false, false, true);
        let (result, _out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Attachment att-1 does not exist"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Attachment att-1 in `status` at `version`, called `title`, on the
    /// content `holder` names by its v2 field and ID.
    fn att_read(
        status: &str,
        version: u32,
        title: &str,
        (holder, id): (&str, &str),
    ) -> serde_json::Value {
        let mut read = serde_json::json!({
            "id": "att-1", "title": title, "status": status, "version": {"number": version}
        });
        read[holder] = id.into();
        read
    }

    const ON_PAGE: (&str, &str) = ("pageId", "12345");

    /// Deletes att-1, with `purge`, answering `y`: it is read as
    /// `asked_about` before the question and as `then` after it. Returns the
    /// result and the queries of the `DELETE` requests sent.
    async fn delete_att_changed_while_asked(
        purge: bool,
        asked_about: serde_json::Value,
        then: serde_json::Value,
    ) -> (Result<()>, Vec<Option<String>>) {
        let server = wiremock::MockServer::start().await;
        for (read, times) in [(asked_about, 1), (then, u64::MAX)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(read))
                .up_to_n_times(times)
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cmd = delete_att(false, false, purge);
        let (result, _out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| r.url.query().map(str::to_string))
            .collect();
        (result, sent)
    }

    /// rust-works/jiraiya#714: a purge, with or without a move to the trash
    /// first, does not delete what the question was not asked about.
    #[tokio::test]
    async fn delete_with_purge_of_an_attachment_changed_while_asked_is_refused() {
        for status in ["current", "trashed"] {
            for (then, changed) in [
                (
                    att_read(status, 2, "a.png", ON_PAGE),
                    "its version (now 2, not 1)",
                ),
                (
                    att_read(status, 2, "b.png", ON_PAGE),
                    "its version (now 2, not 1) and its name (now \"b.png\")",
                ),
                (
                    att_read(status, 1, "b.png", ON_PAGE),
                    "its name (now \"b.png\")",
                ),
                (
                    att_read(status, 1, "a.png", ("blogPostId", "777")),
                    "what holds it (now blog post 777, not page 12345)",
                ),
                (
                    att_read(status, 1, "a.png", ("unknown", "1")),
                    "what holds it (now not given, not page 12345)",
                ),
                (
                    serde_json::json!({
                        "id": "att-1", "title": "a.png", "status": status, "pageId": "12345"
                    }),
                    "its version (now not given, not 1)",
                ),
            ] {
                let asked_about = att_read(status, 1, "a.png", ON_PAGE);
                let (result, sent) = delete_att_changed_while_asked(true, asked_about, then).await;
                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!(
                        "Attachment att-1 was not deleted: {changed} changed while you were \
                         asked, and a purge cannot be undone. Nothing was deleted: look at the \
                         attachment, then run the command again"
                    ),
                    "{status}"
                );
                assert!(sent.is_empty(), "{sent:?}");
            }
        }
    }

    /// An attachment read the same after the answer is deleted as asked, as
    /// is a current one that someone else has moved to the trash meanwhile.
    #[tokio::test]
    async fn delete_with_purge_of_an_unchanged_attachment_goes_ahead() {
        let both = vec![None, Some("purge=true".to_string())];
        let purge = vec![Some("purge=true".to_string())];
        for (asked_in, then_in, expected) in [
            ("current", "current", &both),
            ("current", "trashed", &purge),
            ("trashed", "trashed", &purge),
        ] {
            let (result, sent) = delete_att_changed_while_asked(
                true,
                att_read(asked_in, 3, "a.png", ON_PAGE),
                att_read(then_in, 3, "a.png", ON_PAGE),
            )
            .await;
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(&sent, expected, "{asked_in} then {then_in}");
        }
    }

    /// A move to the trash can be undone, so a change does not stop it.
    #[tokio::test]
    async fn delete_to_the_trash_of_an_attachment_changed_while_asked_goes_ahead() {
        let (result, sent) = delete_att_changed_while_asked(
            false,
            att_read("current", 1, "a.png", ON_PAGE),
            att_read("current", 2, "b.png", ("pageId", "999")),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sent, [None]);
    }

    /// Server and Data Center give the version, name and content holding an
    /// attachment in the read made again after the answer.
    #[tokio::test]
    async fn delete_with_purge_on_server_dc_of_an_attachment_changed_while_asked_is_refused() {
        let server = wiremock::MockServer::start().await;
        for (version, times) in [(1, 1), (2, u64::MAX)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/api/content/att1"))
                .and(wiremock::matchers::query_param("status", "any"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "id": "att1", "type": "attachment", "status": "trashed",
                        "title": "a.png", "version": {"number": version},
                        "container": {"id": "456", "type": "page"}
                    }),
                ))
                .up_to_n_times(times)
                .mount(&server)
                .await;
        }
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let cmd = DeleteCommand {
            attachment_id: "att1".to_string(),
            force: false,
            dry_run: false,
            purge: true,
        };
        let (result, _out) = run_delete_with_io(cmd, &api, b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with("Attachment att1 was not deleted: its version (now 2, not 1) changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A trashed attachment is still purged, and the dry run and question say
    /// it is in the trash.
    #[tokio::test]
    async fn delete_with_purge_of_a_trashed_attachment_purges_it() {
        let server = wiremock::MockServer::start().await;
        mount_attachment_in(&server, "trashed", u64::MAX).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .and(wiremock::matchers::query_param("purge", "true"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;
        let api = delete_test_api(&server);

        let (result, out) = run_delete_with_io(delete_att(false, true, true), &api, b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            out,
            "Would permanently purge trashed attachment att-1 (a.png on page 12345).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        let (result, out) = run_delete_with_io(delete_att(false, false, true), &api, b"y\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            out.starts_with(
                "Permanently purge trashed attachment att-1 (a.png on page 12345)? [y/N] "
            ),
            "{out}"
        );
        assert!(out.contains("Deleted attachment att-1"), "{out}");

        // `--force` reads the status, then sends the purge.
        let sent = server.received_requests().await.unwrap().len();
        let (result, out) = run_delete_with_io(delete_att(true, false, true), &api, b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Deleted attachment att-1"), "{out}");
        assert_eq!(server.received_requests().await.unwrap().len(), sent + 2);
    }

    /// Server and Data Center read a trashed attachment (`status=any`): its
    /// delete is refused in the dry run and the question, and it is purged
    /// from the trash with `--purge`.
    #[tokio::test]
    async fn delete_of_a_trashed_attachment_on_server_dc() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/content/att-1"))
            .and(wiremock::matchers::query_param("status", "any"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "att-1", "type": "attachment", "status": "trashed", "title": "a.png",
                    "container": {"id": "12345", "type": "page"}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/content/att-1"))
            .and(wiremock::matchers::query_param("status", "trashed"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));

        for (force, dry_run) in [(false, true), (false, false), (true, false)] {
            let cmd = delete_att(force, dry_run, false);
            let (result, out) = run_delete_with_io(cmd, &api, b"y\n").await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains(TRASHED_REFUSAL), "{err}");
            assert_eq!(err.contains("would be refused"), dry_run, "{err}");
            assert!(out.is_empty(), "{out}");
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        let (result, out) = run_delete_with_io(delete_att(false, false, true), &api, b"y\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            out.contains("Permanently purge trashed attachment att-1 (a.png on page 12345)?"),
            "{out}"
        );
        assert!(out.contains("Deleted attachment att-1"), "{out}");
    }

    /// `--force` reads the attachment too, so a missing one is named.
    #[tokio::test]
    async fn delete_execute_force_of_a_missing_attachment_fails() {
        let server = wiremock::MockServer::start().await;
        let cmd = delete_att(true, false, false);
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Attachment att-1 does not exist"),
            "{err}"
        );
        assert!(out.is_empty(), "{out}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a dry run of an attachment that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_dry_run_of_a_missing_attachment_fails() {
        let server = wiremock::MockServer::start().await;
        let cmd = DeleteCommand {
            attachment_id: "att-9".to_string(),
            force: false,
            dry_run: true,
            purge: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Attachment att-9 does not exist"),
            "{err}"
        );
        assert!(out.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    async fn mount_delete_mock(server: &wiremock::MockServer, attachment_id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/attachments/{attachment_id}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn run_delete_with_io(
        cmd: DeleteCommand,
        api: &ConfluenceApi,
        input: &[u8],
    ) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(
                api,
                "https://example.atlassian.net",
                &mut reader,
                &mut output,
            )
            .await;
        (result, String::from_utf8(output).unwrap())
    }

    #[tokio::test]
    async fn delete_execute_with_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        mount_delete_mock(&server, "att-1").await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: true,
            dry_run: false,
            purge: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Deleted attachment att-1 from https://example.atlassian.net."));
    }

    #[tokio::test]
    async fn delete_execute_with_dry_run_does_not_call_delete() {
        // No DELETE mock — confirms the API is *not* called on dry-run.
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: true,
            purge: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            out,
            "Would delete attachment att-1 (a.png on page 12345).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_execute_with_dry_run_and_purge_adjusts_wording() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: true,
            purge: true,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            out,
            "Would delete attachment att-1 (a.png on page 12345) permanently: move it to the \
             trash, then purge it.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#560: a purge of a current attachment moves it to
    /// the trash first, asked or forced.
    #[tokio::test]
    async fn delete_with_purge_of_a_current_attachment_trashes_it_first() {
        for (force, answer) in [(false, b"y\n".as_slice()), (true, b"")] {
            let server = wiremock::MockServer::start().await;
            mount_attachment(&server).await;
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .mount(&server)
                .await;

            let cmd = delete_att(force, false, true);
            let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), answer).await;
            assert!(result.is_ok(), "{result:?}");
            assert!(out.contains("Deleted attachment att-1"), "{out}");
            let sent: Vec<_> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "DELETE")
                .map(|r| r.url.query().map(str::to_string))
                .collect();
            assert_eq!(sent, [None, Some("purge=true".to_string())]);
        }
    }

    #[tokio::test]
    async fn delete_execute_dry_run_wins_over_force() {
        // No DELETE mock — dry-run takes precedence and skips the API.
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: true,
            dry_run: true,
            purge: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            out,
            "Would delete attachment att-1 (a.png on page 12345).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_execute_with_prompt_yes_calls_delete() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        mount_delete_mock(&server, "att-1").await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: false,
            purge: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"y\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Delete attachment att-1 (a.png on page 12345)? [y/N]"));
        assert!(out.contains("Deleted attachment att-1"));
    }

    #[tokio::test]
    async fn delete_execute_with_prompt_no_skips_api() {
        // No DELETE mock — confirms the API is *not* called when declined.
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: false,
            purge: true,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_api(&server), b"n\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            out.contains(
                "Delete attachment att-1 (a.png on page 12345) permanently? It is moved to the \
                 trash, then purged, and cannot be restored. [y/N]"
            ),
            "{out}"
        );
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Deleted attachment"));
    }

    #[tokio::test]
    async fn delete_execute_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/api/v2/attachments/att-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let cmd = delete_att(true, false, false);
        let (result, _out) = run_delete_with_io(cmd, &delete_test_api(&server), b"").await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Dry-run with a failing writer covers `?` on guard_destructive_with_io.
    #[tokio::test]
    async fn delete_execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: true,
            purge: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(
                &delete_test_api(&server),
                "https://example.atlassian.net",
                &mut input,
                &mut writer,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Force-mode + failing writer covers `?` on the post-API writeln.
    #[tokio::test]
    async fn delete_execute_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        mount_delete_mock(&server, "att-1").await;
        let cmd = DeleteCommand {
            attachment_id: "att-1".to_string(),
            force: true,
            dry_run: false,
            purge: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(
                &delete_test_api(&server),
                "https://example.atlassian.net",
                &mut input,
                &mut writer,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// End-to-end exercise of the public `execute()` wrapper through the
    /// `AttachmentCommand` dispatch arm.
    #[tokio::test]
    async fn delete_execute_with_force_drives_create_client_and_calls_delete() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        mount_delete_mock(&server, "att-1").await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Delete(DeleteCommand {
                attachment_id: "att-1".to_string(),
                force: true,
                dry_run: false,
                purge: false,
            }),
        };
        cmd.execute().await.unwrap();
    }

    // ── attachment restore (issue rust-works/jiraiya#510) ─────────────

    async fn mount_trashed_attachment(server: &wiremock::MockServer, id: &str, reads: u64) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/attachments/{id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id,
                    "title": "diagram.png",
                    "status": "trashed",
                    "version": {"number": 2},
                    "pageId": "12345"
                })),
            )
            .up_to_n_times(reads)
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

    #[tokio::test]
    async fn restore_with_dry_run_shows_put_request_without_sending() {
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment(&server, "att-1", 1).await;

        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();
        RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: true,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains(
                "Would restore attachment att-1 (diagram.png on page 12345) from the trash."
            ),
            "{text}"
        );
        assert!(text.contains("PUT /wiki/rest/api/content/att-1"), "{text}");
        assert!(text.contains("\"status\": \"current\""), "{text}");
        let puts: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert!(puts.is_empty());
    }

    #[tokio::test]
    async fn restore_with_dry_run_of_current_attachment_says_would_be_refused() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();
        let err = RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: true,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.contains("Restoring attachment att-1 would be refused"),
            "{msg}"
        );
        assert!(msg.contains("not in the trash"), "{msg}");
    }

    #[tokio::test]
    async fn restore_prompts_and_aborts_on_no() {
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment(&server, "att-1", 1).await;

        let mut input = Cursor::new(b"n\n" as &[u8]);
        let mut output = Vec::new();
        RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains(
                "Restore attachment att-1 (diagram.png on page 12345) from the trash? [y/N] "
            ),
            "{text}"
        );
        let puts: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert!(puts.is_empty());
    }

    #[tokio::test]
    async fn restore_prompts_and_restores_on_yes() {
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment(&server, "att-1", 2).await;

        let mut input = Cursor::new(b"y\n" as &[u8]);
        let mut output = Vec::new();
        RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains(
                "Restored attachment att-1 (diagram.png) from the trash on https://example.atlassian.net."
            ),
            "{text}"
        );
        let puts: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT")
            .collect();
        assert_eq!(puts.len(), 1);
    }

    #[tokio::test]
    async fn restore_with_force_skips_prompt_and_restores() {
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment(&server, "att-1", 1).await;

        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();
        RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: true,
            dry_run: false,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains("[y/N]"), "{text}");
        assert!(
            text.contains(
                "Restored attachment att-1 (diagram.png) from the trash on https://example.atlassian.net."
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn restore_execute_with_force_drives_create_client_and_calls_restore() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_trashed_attachment(&server, "att-1", 1).await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Restore(RestoreCommand {
                attachment_id: "att-1".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    async fn restore_refuses_current_attachment_without_dry_run_context() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();
        let err = RestoreCommand {
            attachment_id: "att-1".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(!msg.contains("would be refused"), "{msg}");
        assert!(msg.contains("not in the trash"), "{msg}");
    }

    #[tokio::test]
    async fn restore_rejects_invalid_attachment_id_before_sending() {
        let server = wiremock::MockServer::start().await;
        let mut input = Cursor::new(b"" as &[u8]);
        let mut output = Vec::new();
        let err = RestoreCommand {
            attachment_id: "../bad".to_string(),
            force: true,
            dry_run: false,
        }
        .execute_with_io(
            &delete_test_api(&server),
            "https://example.atlassian.net",
            &mut input,
            &mut output,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("attachment ID"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── extra coverage for print_upload ────────────────────────────

    #[test]
    fn print_upload_confirmation_prints() {
        let mut attachment = sample_attachment("att-1", "diagram.png");
        assert_eq!(
            format_upload_confirmation(&attachment, "12345"),
            "Uploaded diagram.png (id=att-1, file_id=f-1) to page 12345."
        );
        print_upload_confirmation(&attachment, "12345");

        attachment.file_id = None;
        assert_eq!(
            format_upload_confirmation(&attachment, "12345"),
            "Uploaded diagram.png (id=att-1) to page 12345."
        );

        attachment.file_id = Some(String::new());
        assert_eq!(
            format_upload_confirmation(&attachment, "12345"),
            "Uploaded diagram.png (id=att-1) to page 12345."
        );
    }

    #[test]
    fn attachments_listing_without_a_cursor_has_no_note() {
        let page = sample_page(vec![sample_attachment("a", "x.txt")], None);
        let (_, notes) = attachments_listing(&page).rendered(Columnar::Csv);
        assert_eq!(notes, "");
    }
}
