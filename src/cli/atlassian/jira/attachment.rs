//! CLI commands for JIRA issue attachments.

use std::borrow::Cow;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::JiraAttachment;
use crate::atlassian::media_embed::{describe_uploaded, EmbeddableAttachment};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::download::{ensure_nothing_overwritten, save_download, unwritten_destination};
use crate::utils::path::attachment_destinations;
use crate::utils::terminal::{self, safe_eprintln, safe_println, safe_writeln};

/// Image MIME types for filtering.
const IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/svg+xml",
    "image/webp",
];

/// Manages JIRA issue attachments.
#[derive(Parser)]
pub struct AttachmentCommand {
    /// The attachment subcommand to execute.
    #[command(subcommand)]
    pub command: AttachmentSubcommands,
}

/// Attachment subcommands.
#[derive(Subcommand)]
pub enum AttachmentSubcommands {
    /// Lists an issue's attachments without downloading them (mirrors the `jira_attachment_list` MCP tool).
    List(ListCommand),
    /// Uploads one or more files as attachments to an issue and prints the JFM image that embeds each (mirrors the `jira_attachment_upload` MCP tool).
    Upload(UploadCommand),
    /// Downloads all attachments (or filtered by pattern) (mirrors the `jira_attachment_download` MCP tool).
    Download(DownloadCommand),
    /// Downloads only image attachments (mirrors the `jira_attachment_images` MCP tool).
    Images(ImagesCommand),
    /// Deletes an attachment by ID (mirrors the `jira_attachment_delete` MCP tool).
    Delete(DeleteCommand),
}

impl AttachmentCommand {
    /// Executes the attachment command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            AttachmentSubcommands::List(cmd) => cmd.execute().await,
            AttachmentSubcommands::Upload(cmd) => cmd.execute().await,
            AttachmentSubcommands::Download(cmd) => cmd.execute().await,
            AttachmentSubcommands::Images(cmd) => cmd.execute().await,
            AttachmentSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists an issue's attachments without downloading them.
#[derive(Parser)]
pub struct ListCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Executes the list command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&client, &self.key, &self.output).await
    }
}

/// Fetches an issue's attachment metadata and prints it.
async fn run_list(client: &AtlassianClient, key: &str, output: &OutputFormat) -> Result<()> {
    let attachments = client.get_attachments(key).await?;
    print_listing(&attachments, output, || attachments_listing(&attachments))
}

/// An issue's attachments as a listing: ID, size, MIME type and file name.
/// `table` shows the size rounded to a unit, `csv` and `plain` in bytes.
fn attachments_listing(attachments: &[JiraAttachment]) -> Listing {
    let rows = attachments.iter().map(|attachment| {
        vec![
            Cell::new(&attachment.id),
            Cell::new(attachment.size.to_string()).shown_as(format_size(attachment.size)),
            Cell::new(&attachment.mime_type),
            Cell::new(&attachment.filename),
        ]
    });
    Listing::new(Table::new(["ID", "SIZE", "TYPE", "FILENAME"]).rows(rows))
        .empty_text("No attachments found.")
}

/// Uploads one or more files as attachments to an issue.
#[derive(Parser)]
pub struct UploadCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Path(s) to the local file(s) to upload.
    #[arg(required = true, num_args = 1..)]
    pub files: Vec<PathBuf>,
}

impl UploadCommand {
    /// Executes the upload command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_upload(&client, &self.key, &self.files).await
    }
}

/// Uploads the given files to an issue and prints the created attachments,
/// each with the JFM image that embeds it when its media ID could be read (a
/// warning says when it could not).
async fn run_upload(client: &AtlassianClient, key: &str, files: &[PathBuf]) -> Result<()> {
    let attachments = client.upload_attachments(key, files).await?;
    let described = describe_uploaded(client, attachments).await;
    safe_println!("{}", format_upload_report(key, &described).trim_end());
    Ok(())
}

/// The report [`run_upload`] prints: a line per attachment, and under it the
/// `jfm:` image that embeds it, when known.
fn format_upload_report(key: &str, uploaded: &[EmbeddableAttachment<JiraAttachment>]) -> String {
    let mut report = format!("Uploaded {} file(s) to {key}:\n", uploaded.len());
    for described in uploaded {
        let attachment = &described.attachment;
        report.push_str(&format!(
            "  {} (id={}, {})\n",
            terminal::line(&attachment.filename),
            attachment.id,
            format_size(attachment.size)
        ));
        if let Some(jfm) = &described.jfm {
            report.push_str(&format!("    jfm: {}\n", terminal::line(jfm)));
        }
    }
    report
}

/// Deletes an attachment by ID.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Attachment ID.
    pub attachment_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the
    /// attachment to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&client, &instance_url, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client, instance URL, and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("attachment ID", &self.attachment_id)?;
        if !self.force || self.dry_run {
            // Read the attachment first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490).
            let target = client.attachment_delete_target(&self.attachment_id).await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");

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
        }

        client.delete_attachment(&self.attachment_id).await?;
        safe_writeln!(
            writer,
            "Deleted attachment {} from {}.",
            self.attachment_id,
            instance_url
        )?;

        Ok(())
    }
}

/// Downloads all attachments for an issue.
#[derive(Parser)]
pub struct DownloadCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output directory (defaults to current directory). Nothing is downloaded
    /// if a file is already there, unless `--overwrite` is passed. Attachments
    /// sharing a name each get their ID in the file name.
    #[arg(long, default_value = ".")]
    pub output_dir: String,

    /// Filter filenames by substring (case-insensitive).
    #[arg(long)]
    pub filter: Option<String>,

    /// Replaces files that already exist.
    #[arg(long)]
    pub overwrite: bool,
}

impl DownloadCommand {
    /// Fetches attachment metadata and downloads matching files.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_download(
            &client,
            &self.key,
            &self.output_dir,
            self.filter.as_deref(),
            self.overwrite,
        )
        .await
    }
}

/// Fetches, filters, and downloads attachments for an issue.
async fn run_download(
    client: &AtlassianClient,
    key: &str,
    output_dir: &str,
    filter: Option<&str>,
    overwrite: bool,
) -> Result<()> {
    let attachments = client.get_attachments(key).await?;
    let filtered = filter_attachments(&attachments, filter);

    if filtered.is_empty() {
        println!("No attachments found.");
        return Ok(());
    }

    download_files(client, &filtered, output_dir, overwrite).await?;

    safe_println!(
        "Downloaded {} file(s) to {}.",
        filtered.len(),
        named_directory(output_dir)
    );
    Ok(())
}

/// Downloads only image attachments for an issue.
#[derive(Parser)]
pub struct ImagesCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output directory (defaults to current directory). Nothing is downloaded
    /// if a file is already there, unless `--overwrite` is passed. Images
    /// sharing a name each get their ID in the file name.
    #[arg(long, default_value = ".")]
    pub output_dir: String,

    /// Replaces files that already exist.
    #[arg(long)]
    pub overwrite: bool,
}

impl ImagesCommand {
    /// Fetches attachment metadata and downloads image files.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_images(&client, &self.key, &self.output_dir, self.overwrite).await
    }
}

/// Fetches and downloads image attachments for an issue.
async fn run_images(
    client: &AtlassianClient,
    key: &str,
    output_dir: &str,
    overwrite: bool,
) -> Result<()> {
    let attachments = client.get_attachments(key).await?;
    let images = filter_images(&attachments);

    if images.is_empty() {
        println!("No image attachments found.");
        return Ok(());
    }

    download_files(client, &images, output_dir, overwrite).await?;

    safe_println!(
        "Downloaded {} image(s) to {}.",
        images.len(),
        named_directory(output_dir)
    );
    Ok(())
}

/// `dir`, as a sentence that ends with it names it: a bare `.` would read
/// `to ..`, the parent directory (rust-works/jiraiya#508).
fn named_directory(dir: &str) -> Cow<'_, str> {
    match dir.trim_end_matches(std::path::is_separator) {
        "." => Cow::Borrowed("the current directory"),
        trimmed if trimmed.ends_with('.') => Cow::Owned(format!("`{dir}`")),
        _ => Cow::Borrowed(dir),
    }
}

/// Filters attachments by a case-insensitive substring match on filename.
fn filter_attachments<'a>(
    attachments: &'a [JiraAttachment],
    filter: Option<&str>,
) -> Vec<&'a JiraAttachment> {
    match filter {
        Some(pattern) => {
            let pattern_lower = pattern.to_lowercase();
            attachments
                .iter()
                .filter(|a| a.filename.to_lowercase().contains(&pattern_lower))
                .collect()
        }
        None => attachments.iter().collect(),
    }
}

/// Filters attachments to only images by MIME type.
fn filter_images(attachments: &[JiraAttachment]) -> Vec<&JiraAttachment> {
    attachments
        .iter()
        .filter(|a| IMAGE_MIME_TYPES.contains(&a.mime_type.as_str()))
        .collect()
}

/// Creates the output directory if it doesn't exist.
fn ensure_dir(dir: &str) -> Result<()> {
    if !Path::new(dir).exists() {
        fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create output directory: {dir}"))?;
    }
    Ok(())
}

/// Downloads attachments into the output directory, creating it if needed.
///
/// Without `overwrite`, nothing is downloaded if any destination already holds
/// a file.
async fn download_files(
    client: &AtlassianClient,
    attachments: &[&JiraAttachment],
    output_dir: &str,
    overwrite: bool,
) -> Result<()> {
    let destinations = attachment_destinations(
        Path::new(output_dir),
        attachments
            .iter()
            .map(|a| (a.filename.as_str(), a.id.as_str())),
    );
    if !overwrite {
        ensure_nothing_overwritten(&destinations)?;
    }
    ensure_dir(output_dir)?;

    let mut written = Vec::with_capacity(destinations.len());
    for (attachment, destination) in attachments.iter().zip(destinations) {
        let path = unwritten_destination(&destination, &attachment.id, &written);
        download_file(client, attachment, &path, overwrite).await?;
        written.push(path);
    }
    Ok(())
}

/// Downloads a single attachment to `path`.
async fn download_file(
    client: &AtlassianClient,
    attachment: &JiraAttachment,
    path: &Path,
    overwrite: bool,
) -> Result<()> {
    // Say where it goes when that is not under its own name.
    let saved_as = match path.file_name() {
        Some(name) if name.to_string_lossy() != attachment.filename => {
            format!(" to {}", terminal::line(&path.display().to_string()))
        }
        _ => String::new(),
    };
    safe_eprintln!(
        "Downloading {} ({}){saved_as}...",
        terminal::line(&attachment.filename),
        format_size(attachment.size)
    );
    let data = client.get_bytes(&attachment.content_url).await?;
    save_download(path, &data, overwrite)
}

/// Formats a file size for display.
fn format_size(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample_attachment(id: &str, filename: &str, mime_type: &str, size: u64) -> JiraAttachment {
        JiraAttachment {
            id: id.to_string(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            size,
            content_url: format!("https://org.atlassian.net/attachment/{id}"),
        }
    }

    // ── filter_attachments ─────────────────────────────────────────

    #[test]
    fn filter_no_pattern_returns_all() {
        let attachments = vec![
            sample_attachment("1", "file.txt", "text/plain", 100),
            sample_attachment("2", "image.png", "image/png", 200),
        ];
        let result = filter_attachments(&attachments, None);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn filter_by_pattern() {
        let attachments = vec![
            sample_attachment("1", "screenshot.png", "image/png", 100),
            sample_attachment("2", "report.pdf", "application/pdf", 200),
            sample_attachment("3", "Screenshot_2.png", "image/png", 300),
        ];
        let result = filter_attachments(&attachments, Some("screenshot"));
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn filter_no_match() {
        let attachments = vec![sample_attachment("1", "file.txt", "text/plain", 100)];
        let result = filter_attachments(&attachments, Some("nonexistent"));
        assert!(result.is_empty());
    }

    // ── filter_images ──────────────────────────────────────────────

    #[test]
    fn filter_images_mixed() {
        let attachments = vec![
            sample_attachment("1", "photo.png", "image/png", 100),
            sample_attachment("2", "doc.pdf", "application/pdf", 200),
            sample_attachment("3", "icon.gif", "image/gif", 50),
            sample_attachment("4", "page.svg", "image/svg+xml", 75),
            sample_attachment("5", "hero.webp", "image/webp", 150),
            sample_attachment("6", "photo.jpg", "image/jpeg", 300),
        ];
        let result = filter_images(&attachments);
        assert_eq!(result.len(), 5);
    }

    #[test]
    fn filter_images_none() {
        let attachments = vec![
            sample_attachment("1", "doc.pdf", "application/pdf", 200),
            sample_attachment("2", "data.json", "application/json", 100),
        ];
        let result = filter_images(&attachments);
        assert!(result.is_empty());
    }

    // ── format_size ────────────────────────────────────────────────

    #[test]
    fn format_size_bytes() {
        assert_eq!(format_size(500), "500 B");
    }

    #[test]
    fn format_size_kilobytes() {
        assert_eq!(format_size(2048), "2.0 KB");
    }

    #[test]
    fn format_size_megabytes() {
        assert_eq!(format_size(5_242_880), "5.0 MB");
    }

    #[test]
    fn format_size_zero() {
        assert_eq!(format_size(0), "0 B");
    }

    // ── ensure_dir ─────────────────────────────────────────────────

    #[test]
    fn ensure_dir_creates_directory() {
        let temp = tempfile::tempdir().unwrap();
        let new_dir = temp.path().join("subdir");
        ensure_dir(new_dir.to_str().unwrap()).unwrap();
        assert!(new_dir.exists());
    }

    #[test]
    fn ensure_dir_existing_is_ok() {
        let temp = tempfile::tempdir().unwrap();
        ensure_dir(temp.path().to_str().unwrap()).unwrap();
    }

    // ── run_download (wiremock) ──────────────────────────────────────

    #[tokio::test]
    async fn run_download_success() {
        let server = wiremock::MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "attachment": [{
                            "id": "1",
                            "filename": "test.txt",
                            "mimeType": "text/plain",
                            "size": 5,
                            "content": content_url
                        }]
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/attachment/1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"hello".as_slice()))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let result = run_download(
            &client,
            "PROJ-1",
            temp.path().to_str().unwrap(),
            None,
            false,
        )
        .await;
        assert!(result.is_ok());
        assert!(temp.path().join("test.txt").exists());
    }

    #[tokio::test]
    async fn run_download_sanitizes_traversal_filename() {
        let server = wiremock::MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "attachment": [{
                            "id": "1",
                            "filename": "../../evil.txt",
                            "mimeType": "text/plain",
                            "size": 4,
                            "content": content_url
                        }]
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/attachment/1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"EVIL".as_slice()))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        run_download(
            &client,
            "PROJ-1",
            temp.path().to_str().unwrap(),
            None,
            false,
        )
        .await
        .unwrap();
        assert!(temp.path().join("evil.txt").exists());
        let escaped = temp.path().parent().unwrap().parent().unwrap();
        assert!(!escaped.join("evil.txt").exists());
    }

    #[tokio::test]
    async fn run_download_empty() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"attachment": []}})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let result = run_download(&client, "PROJ-1", ".", None, false).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_download_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let err = run_download(&client, "NOPE-1", ".", None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── run_images (wiremock) ─────────────────────────────────────────

    #[tokio::test]
    async fn run_images_success() {
        let server = wiremock::MockServer::start().await;
        let content_url = format!("{}/attachment/1", server.uri());

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "fields": {
                        "attachment": [
                            {"id": "1", "filename": "photo.png", "mimeType": "image/png", "size": 100, "content": content_url},
                            {"id": "2", "filename": "doc.pdf", "mimeType": "application/pdf", "size": 200, "content": "https://example.com/2"}
                        ]
                    }
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/attachment/1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_bytes(b"\x89PNG".as_slice()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let result = run_images(&client, "PROJ-1", temp.path().to_str().unwrap(), false).await;
        assert!(result.is_ok());
        assert!(temp.path().join("photo.png").exists());
    }

    #[tokio::test]
    async fn run_images_no_images() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({
                    "fields": {
                        "attachment": [
                            {"id": "1", "filename": "doc.pdf", "mimeType": "application/pdf", "size": 200, "content": "https://example.com/1"}
                        ]
                    }
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let result = run_images(&client, "PROJ-1", ".", false).await;
        assert!(result.is_ok());
    }

    /// rust-works/jiraiya#508: a download into `.` no longer ends `to ..`.
    #[test]
    fn a_directory_of_dots_is_named_so_a_sentence_can_end_with_it() {
        for (dir, named) in [
            (".", "the current directory"),
            ("./", "the current directory"),
            ("..", "`..`"),
            ("out/..", "`out/..`"),
            ("../files", "../files"),
            ("/tmp/out", "/tmp/out"),
        ] {
            assert_eq!(named_directory(dir), named, "{dir}");
        }
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn attachment_command_download_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Download(DownloadCommand {
                key: "PROJ-1".to_string(),
                output_dir: ".".to_string(),
                filter: None,
                overwrite: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Download(_)));
    }

    #[test]
    fn attachment_command_images_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Images(ImagesCommand {
                key: "PROJ-1".to_string(),
                output_dir: ".".to_string(),
                overwrite: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Images(_)));
    }

    #[test]
    fn download_command_with_filter() {
        let cmd = DownloadCommand {
            key: "PROJ-1".to_string(),
            output_dir: "/tmp/out".to_string(),
            filter: Some("screenshot".to_string()),
            overwrite: false,
        };
        assert_eq!(cmd.filter.as_deref(), Some("screenshot"));
    }

    #[test]
    fn attachment_command_upload_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Upload(UploadCommand {
                key: "PROJ-1".to_string(),
                files: vec![PathBuf::from("a.txt")],
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Upload(_)));
    }

    #[test]
    fn attachment_command_delete_variant() {
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Delete(DeleteCommand {
                attachment_id: "10042".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, AttachmentSubcommands::Delete(_)));
    }

    // ── run_upload (wiremock) ────────────────────────────────────────

    #[tokio::test]
    async fn run_upload_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/attachments",
            ))
            .and(wiremock::matchers::header("X-Atlassian-Token", "no-check"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 5, "content": "https://example.com/10001"}
            ])))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        fs::write(&file, b"hello").unwrap();

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let result = run_upload(&client, "PROJ-1", &[file]).await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn format_upload_report_prints_jfm_when_known() {
        let attachment = |id: &str| JiraAttachment {
            id: id.to_string(),
            filename: "shot.png".to_string(),
            mime_type: "image/png".to_string(),
            size: 5,
            content_url: String::new(),
        };
        let uploaded = [
            EmbeddableAttachment {
                attachment: attachment("10001"),
                media_id: Some("m-1".to_string()),
                collection: Some(String::new()),
                jfm: Some("![shot.png](){type=file id=m-1 collection=}".to_string()),
            },
            EmbeddableAttachment {
                attachment: attachment("10002"),
                media_id: None,
                collection: None,
                jfm: None,
            },
        ];
        let report = format_upload_report("PROJ-1", &uploaded);
        assert_eq!(
            report,
            "Uploaded 2 file(s) to PROJ-1:\n  shot.png (id=10001, 5 B)\n    jfm: \
             ![shot.png](){type=file id=m-1 collection=}\n  shot.png (id=10002, 5 B)\n"
        );
    }

    // ── DeleteCommand::execute_with_io (wiremock, injected IO) ────────

    fn delete_test_client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    async fn mount_delete_mock(server: &wiremock::MockServer, attachment_id: &str) {
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(format!(
                "/rest/api/3/attachment/{attachment_id}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn run_delete_with_io(
        cmd: DeleteCommand,
        client: &AtlassianClient,
        input: &[u8],
    ) -> (Result<()>, String) {
        let mut reader = std::io::Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd
            .execute_with_io(
                client,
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
        mount_delete_mock(&server, "10042").await;

        let cmd = DeleteCommand {
            attachment_id: "10042".to_string(),
            force: true,
            dry_run: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_client(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Deleted attachment 10042 from https://example.atlassian.net."));
    }

    /// Answers the read of attachment 10042, `report.pdf`, that a delete's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn mount_attachment(server: &wiremock::MockServer) {
        crate::test_support::mount_delete_target(
            server,
            "/rest/api/3/attachment/10042",
            serde_json::json!({"id": "10042", "filename": "report.pdf"}),
        )
        .await;
    }

    #[tokio::test]
    async fn delete_execute_with_dry_run_does_not_call_delete() {
        // No DELETE mock — confirms the API is *not* called on dry-run.
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "10042".to_string(),
            force: false,
            dry_run: true,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_client(&server), b"").await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(out, "Would delete attachment 10042 (report.pdf).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a dry run of an attachment that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_dry_run_of_a_missing_attachment_fails() {
        let server = wiremock::MockServer::start().await;
        let cmd = DeleteCommand {
            attachment_id: "99999".to_string(),
            force: false,
            dry_run: true,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_client(&server), b"").await;
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Attachment 99999 does not exist"),
            "{err}"
        );
        assert!(out.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_execute_with_prompt_yes_calls_delete() {
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;
        mount_delete_mock(&server, "10042").await;

        let cmd = DeleteCommand {
            attachment_id: "10042".to_string(),
            force: false,
            dry_run: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_client(&server), b"y\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("Delete attachment 10042 (report.pdf)? [y/N]"));
        assert!(out.contains("Deleted attachment 10042"));
    }

    #[tokio::test]
    async fn delete_execute_with_prompt_no_skips_api() {
        // No DELETE mock — confirms the API is *not* called when declined.
        let server = wiremock::MockServer::start().await;
        mount_attachment(&server).await;

        let cmd = DeleteCommand {
            attachment_id: "10042".to_string(),
            force: false,
            dry_run: false,
        };
        let (result, out) = run_delete_with_io(cmd, &delete_test_client(&server), b"n\n").await;
        assert!(result.is_ok(), "{result:?}");
        assert!(!out.contains("Deleted attachment"));
    }

    // ── execute() wrappers via dispatch (create_client boundary) ────
    //
    // These drive AttachmentCommand::execute → the subcommand execute() →
    // create_client(), pointing the credential env at a wiremock server so the
    // real credential-loading path runs end to end.

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_command_upload_dispatch_via_mock() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/attachments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10001", "filename": "log.txt", "mimeType": "text/plain", "size": 2, "content": "https://example.com/10001"}
            ])))
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        fs::write(&file, b"hi").unwrap();

        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Upload(UploadCommand {
                key: "PROJ-1".to_string(),
                files: vec![file],
            }),
        };
        cmd.execute().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_command_delete_dispatch_via_mock() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/attachment/10042"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());

        // force: true skips the prompt, so stdin is never read.
        let cmd = AttachmentCommand {
            command: AttachmentSubcommands::Delete(DeleteCommand {
                attachment_id: "10042".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        cmd.execute().await.unwrap();
    }

    // ── existing files and shared names ────────────────────────────

    /// Mocks issue `PROJ-1` with one attachment per `(id, filename)`, each
    /// holding its own ID.
    async fn mock_attachments(server: &wiremock::MockServer, attachments: &[(&str, &str)]) {
        let list: Vec<_> = attachments
            .iter()
            .map(|(id, filename)| {
                serde_json::json!({
                    "id": id, "filename": filename, "mimeType": "image/png", "size": 1,
                    "content": format!("{}/content/{id}", server.uri())
                })
            })
            .collect();
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"attachment": list}})),
            )
            .mount(server)
            .await;
        for (id, _) in attachments {
            wiremock::Mock::given(wiremock::matchers::path(format!("/content/{id}")))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(*id))
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    async fn existing_files_are_kept_unless_overwrite_is_passed() {
        let server = wiremock::MockServer::start().await;
        mock_attachments(&server, &[("1", "new.png"), ("2", "mine.png")]).await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_str().unwrap();
        std::fs::write(temp.path().join("mine.png"), "mine").unwrap();
        let read = |name: &str| std::fs::read_to_string(temp.path().join(name)).unwrap();

        for error in [
            run_download(&client, "PROJ-1", dir, None, false)
                .await
                .unwrap_err(),
            run_images(&client, "PROJ-1", dir, false).await.unwrap_err(),
        ] {
            assert!(error.to_string().contains("mine.png"), "{error}");
        }
        // Nothing at all was downloaded.
        assert_eq!(read("mine.png"), "mine");
        assert!(!temp.path().join("new.png").exists());
        assert!(!server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().starts_with("/content/")));

        run_download(&client, "PROJ-1", dir, None, true)
            .await
            .unwrap();
        assert_eq!(read("mine.png"), "2");
        assert_eq!(read("new.png"), "1");
    }

    #[tokio::test]
    async fn attachments_sharing_a_name_are_all_saved() {
        let server = wiremock::MockServer::start().await;
        mock_attachments(&server, &[("1", "image.png"), ("2", "image.png")]).await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let temp = tempfile::tempdir().unwrap();

        run_images(&client, "PROJ-1", temp.path().to_str().unwrap(), false)
            .await
            .unwrap();

        for id in ["1", "2"] {
            let saved = temp.path().join(format!("image-{id}.png"));
            assert_eq!(std::fs::read_to_string(saved).unwrap(), id);
        }
    }

    // ── list ───────────────────────────────────────────────────────

    #[test]
    fn attachment_listing_lists_id_size_type_and_name() {
        let listing = attachments_listing(&[
            sample_attachment("10001", "screenshot.png", "image/png", 2048),
            sample_attachment("7", "notes.txt", "text/plain", 12),
        ]);
        assert_eq!(
            listing.table_view(),
            "ID     SIZE    TYPE        FILENAME\n\
             -----  ------  ----------  --------\n\
             10001  2.0 KB  image/png   screenshot.png\n\
             7      12 B    text/plain  notes.txt\n"
        );
        // Sizes are in bytes in the data formats.
        assert_eq!(
            listing.csv_view(),
            "\"ID\",SIZE,TYPE,FILENAME\r\n10001,2048,image/png,screenshot.png\r\n\
             7,12,text/plain,notes.txt\r\n"
        );
    }

    #[test]
    fn attachment_table_says_when_there_are_none() {
        assert_eq!(
            attachments_listing(&[]).table_view(),
            "No attachments found.\n"
        );
    }

    #[tokio::test]
    async fn run_list_reads_attachment_metadata_only() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("fields", "attachment"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {"attachment": [{
                        "id": "10001",
                        "filename": "a.png",
                        "mimeType": "image/png",
                        "size": 10,
                        "content": "https://example.atlassian.net/attachment/10001"
                    }]}
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = delete_test_client(&server);
        run_list(&client, "PROJ-1", &OutputFormat::Table)
            .await
            .unwrap();
        run_list(&client, "PROJ-1", &OutputFormat::Json)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_list_propagates_api_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;

        let client = delete_test_client(&server);
        let err = run_list(&client, "NOPE-1", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }
}
