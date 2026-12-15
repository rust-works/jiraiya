//! CLI command for recursively downloading Confluence page trees, and single
//! blog posts.

mod html;
mod old_copies;

pub use old_copies::OldCopy;

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use clap::{ArgGroup, Parser, ValueEnum};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::atlassian::api::AtlassianApi;
use crate::atlassian::confluence_api::{ConfluenceApi, ContentTypeHint, DOWNLOAD_CLI};
use crate::atlassian::confluence_push::locate_manifest;
use crate::atlassian::confluence_types::{
    ChildPage, ConfluenceAttachment, ConfluenceContentType, PAGE_CONTENT_TYPE,
};
use crate::atlassian::document::content_item_to_document;
use crate::atlassian::warnings;
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::request_log;
use crate::utils::checked_file::read_resolved_to_string;
use crate::utils::download::{holds_a_file, replace_file, unwritten_destination};
use crate::utils::path::{attachment_destinations, id_component};
use crate::utils::terminal::{self, safe_eprintln, safe_write, safe_writeln};

/// What a download writes for each page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum DownloadFormat {
    /// JFM markdown (default).
    #[default]
    Jfm,
    /// Raw ADF JSON.
    Adf,
    /// HTML to open in a browser, as the page shows. Read-only.
    Html,
}

impl From<ContentFormat> for DownloadFormat {
    fn from(format: ContentFormat) -> Self {
        match format {
            ContentFormat::Jfm => Self::Jfm,
            ContentFormat::Adf => Self::Adf,
        }
    }
}

impl DownloadFormat {
    /// The extension of a page's content file.
    fn extension(self) -> &'static str {
        match self {
            Self::Jfm => "md",
            Self::Adf => "json",
            Self::Html => "html",
        }
    }
}

/// Behavior when a file already exists at the download target.
#[derive(Clone, Debug, Default, ValueEnum)]
pub enum OnConflict {
    /// Overwrite, but backup the old file first (default).
    #[default]
    Backup,
    /// Skip — don't touch existing files.
    Skip,
    /// Overwrite without backup.
    Overwrite,
}

/// Recursively downloads a Confluence page tree.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("source")
        .required(true)
        .args(["id", "space"]),
))]
pub struct DownloadCommand {
    /// Root Confluence page or folder ID to start from, or a blog post ID with
    /// `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: Option<String>,

    /// The ID is a blog post's.
    #[arg(long, conflicts_with = "space")]
    pub blog: bool,

    /// Space key — downloads every top-level page in the space. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Output directory.
    #[arg(long, alias = "output", default_value = ".")]
    pub output_dir: PathBuf,

    /// Output format per page.
    ///
    /// `html` writes each page as `index.html`, to open in a browser, with an
    /// `index.html` listing them in the output directory. Links between the
    /// exported pages work offline, and so do attached raster images (not SVG)
    /// with `--include-attachments`. Scripts, forms and frames are left out and
    /// nothing is loaded from elsewhere. Nothing reads these pages back.
    #[arg(long, value_enum, default_value_t = DownloadFormat::Jfm)]
    pub format: DownloadFormat,

    /// Maximum concurrent downloads, at least 1.
    #[arg(long, default_value_t = 8)]
    pub concurrency: usize,

    /// Maximum tree depth (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    pub max_depth: u32,

    /// Only download pages whose title contains this substring (case-insensitive).
    /// Children of non-matching pages are still traversed.
    #[arg(long)]
    pub title_filter: Option<String>,

    /// Use manifest for ID-aware resume: skip pages whose files are already
    /// downloaded, and restore any that have been deleted.
    #[arg(long)]
    pub resume: bool,

    /// Also download each page's attachment binaries into an `attachments/`
    /// subdirectory beside its content file.
    #[arg(long)]
    pub include_attachments: bool,

    /// What to do when a page or attachment file already exists.
    ///
    /// The old files of a page renamed or moved since the last download are
    /// moved under `.backups/`, or left where they are with `skip`.
    #[arg(long, value_enum, default_value_t = OnConflict::Backup)]
    pub on_conflict: OnConflict,
}

/// A page to download, or other content to look for pages under.
struct PageTask {
    id: String,
    content_type: String,
    title: String,
    dir: PathBuf,
    depth: u32,
    parent_id: Option<String>,
    /// The parent of the item this download started at, above this one.
    root_parent_id: Option<String>,
}

impl PageTask {
    /// The manifest's record of this page, whose content file is at `path`.
    fn manifest_entry(&self, path: &str) -> ManifestEntry {
        ManifestEntry {
            title: self.title.clone(),
            path: path.to_string(),
            parent_id: self.parent_id.clone(),
            root: Some(DownloadRoot {
                parent_id: self.root_parent_id.clone(),
            }),
        }
    }
}

/// Shared download configuration.
struct DownloadConfig {
    format: DownloadFormat,
    ext: String,
    instance_url: String,
    on_conflict: OnConflict,
    output_dir: PathBuf,
    backup_dir: PathBuf,
    include_attachments: bool,
    /// Whether an HTML export may look up the Jira issues a page shows.
    read_jira: bool,
    /// Whether an HTML export has a contents page for its pages to link to.
    contents: bool,
    /// The pages of an HTML export, set once the tree is listed.
    export: OnceLock<html::ExportSet>,
}

/// Download statistics.
struct DownloadStats {
    downloaded: AtomicUsize,
    skipped: AtomicUsize,
    clobbered: AtomicUsize,
    failed: AtomicUsize,
    /// Items whose children could not be listed.
    unlisted: AtomicUsize,
    attachments_failed: AtomicUsize,
    /// Images an HTML export shows as a link or a name.
    images_left_out: AtomicUsize,
}

impl DownloadStats {
    fn new() -> Self {
        Self {
            downloaded: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            clobbered: AtomicUsize::new(0),
            failed: AtomicUsize::new(0),
            unlisted: AtomicUsize::new(0),
            attachments_failed: AtomicUsize::new(0),
            images_left_out: AtomicUsize::new(0),
        }
    }
}

/// Manifest entry for a downloaded page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub title: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Where the download that wrote this entry started, which says what the
    /// topmost directory of `path` is under. Manifests of earlier versions have
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<DownloadRoot>,
}

/// What the item a download started at is under.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadRoot {
    /// Its parent, or `None` at the top of a space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// Per-page metadata written alongside the content file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageMeta {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// A single log entry recorded per page action.
#[derive(Debug, Clone)]
struct LogEntry {
    action: String,
    id: String,
    path: String,
    detail: String,
}

/// Parameters for a recursive download, decoupled from CLI parsing.
pub struct DownloadParams {
    /// Root page ID to start downloading from.
    pub id: Option<String>,
    /// The ID is a blog post's, downloaded on its own.
    pub blog: bool,
    /// How the caller says the ID is a blog post's or a page's, named when a
    /// download is given the other type's ID, or one it cannot take:
    /// [`DOWNLOAD_CLI`] or
    /// [`crate::atlassian::confluence_api::DOWNLOAD_MCP`].
    pub content_type_hint: ContentTypeHint,
    /// Space key — download all top-level pages in the space.
    pub space: Option<String>,
    /// Target directory for downloaded files.
    pub output_dir: PathBuf,
    /// Per-page output format.
    pub format: DownloadFormat,
    /// Whether an HTML export may look up the Jira issues a page shows. An MCP
    /// server whose tool selection hides `jira_read` does not.
    pub read_jira: bool,
    /// Maximum concurrent fetches.
    pub concurrency: usize,
    /// Maximum tree depth (0 = unlimited).
    pub max_depth: u32,
    /// Only download pages whose title contains this substring (case-insensitive).
    pub title_filter: Option<String>,
    /// Use manifest to skip already-downloaded pages.
    pub resume: bool,
    /// Also download each page's attachment binaries.
    pub include_attachments: bool,
    /// Behavior when a file already exists at the target.
    pub on_conflict: OnConflict,
    /// Atlassian instance URL for building JFM frontmatter links.
    pub instance_url: String,
}

impl DownloadParams {
    /// Builds params from a CLI command and the resolved instance URL.
    fn from_command(cmd: DownloadCommand, instance_url: String) -> Self {
        Self {
            id: cmd.id,
            blog: cmd.blog,
            content_type_hint: DOWNLOAD_CLI,
            space: cmd.space,
            output_dir: cmd.output_dir,
            format: cmd.format,
            read_jira: true,
            concurrency: cmd.concurrency,
            max_depth: cmd.max_depth,
            title_filter: cmd.title_filter,
            resume: cmd.resume,
            include_attachments: cmd.include_attachments,
            on_conflict: cmd.on_conflict,
            instance_url,
        }
    }
}

impl DownloadCommand {
    /// Executes the recursive download.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = Arc::new(ConfluenceApi::new(client));
        let params = DownloadParams::from_command(self, instance_url);
        run_download(&api, &params).await?;
        Ok(())
    }
}

/// A download stopped by its cancellation token
/// ([`run_download_until`]): the error it ends with.
#[derive(Debug)]
pub struct DownloadCancelled {
    /// The pages this run downloaded or found in place before it stopped.
    pub pages: usize,
    /// The output directory, whose `manifest.json` lists them.
    pub output_dir: PathBuf,
    /// Why `manifest.json` could not be written, if it could not.
    pub manifest_error: Option<String>,
    /// That old files of renamed or moved pages were moved, if any were.
    pub moved: Option<String>,
}

impl std::fmt::Display for DownloadCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.pages == 0 {
            return write!(f, "Download cancelled before any page was downloaded");
        }
        let manifest = self.output_dir.join(MANIFEST_FILE).display().to_string();
        let listed = match &self.manifest_error {
            None => format!("{manifest} lists the pages in place"),
            Some(error) => format!("{manifest} could not be written to list them: {error}"),
        };
        let moved = self
            .moved
            .as_ref()
            .map(|note| format!(". {note}"))
            .unwrap_or_default();
        write!(
            f,
            "Download cancelled after {} page(s); the rest were not downloaded. {listed}{moved}",
            self.pages
        )
    }
}

impl std::error::Error for DownloadCancelled {}

/// What a finished download did. The CLI has said it all as it went; the MCP
/// tool returns it.
#[derive(Debug, Default)]
#[cfg_attr(not(feature = "mcp"), allow(dead_code))]
pub struct Downloaded {
    /// The manifest entries of the pages this run found or put in place, by
    /// page ID.
    pub pages: BTreeMap<String, ManifestEntry>,
    /// The old copies of pages this run put in another directory.
    pub old_copies: Vec<OldCopy>,
    /// The IDs of the pages `resume` skipped: they are among `pages`, and were
    /// not read again.
    pub resumed: BTreeSet<String>,
    /// The contents page of an HTML export, if this run wrote it.
    pub contents: Option<PathBuf>,
    /// The images the pages of an HTML export written by this run show as a
    /// link or a name, having no file of them.
    pub images_left_out: usize,
}

/// Recursively downloads a Confluence page tree.
///
/// A page that the manifest records in another directory, and that was renamed
/// or moved on the site since, has its old files moved into the run's backup
/// directory once the manifest is written ([`OldCopy`]).
pub async fn run_download(api: &Arc<ConfluenceApi>, params: &DownloadParams) -> Result<Downloaded> {
    run_download_until(api, params, &CancellationToken::new()).await
}

/// [`run_download`], stopped when `cancel` fires (an MCP client's
/// cancellation, rust-works/jiraiya#417).
///
/// The tree walk stops before its next item, a listing in flight is
/// abandoned, and the download tasks are aborted. A task stops at its next
/// `.await`, and every page and attachment file is written whole with no
/// `.await` in the middle ([`replace_file`]), so none is left half-written.
/// (A backup copy or directory creation already handed to `tokio::fs` runs on
/// a blocking thread, and completes even so.) Once the walk has started,
/// `manifest.json` and `download.log` are then written for the pages that
/// finished, the old copies of any of them that moved are seen to as at the end
/// of a whole run, and the run fails with [`DownloadCancelled`]. Dropping the
/// future also aborts the tasks, as they belong to its [`JoinSet`].
pub async fn run_download_until(
    api: &Arc<ConfluenceApi>,
    params: &DownloadParams,
    cancel: &CancellationToken,
) -> Result<Downloaded> {
    // With no permits, no page would ever be fetched.
    if params.concurrency == 0 {
        anyhow::bail!("Invalid concurrency 0: it must be at least 1");
    }
    // The tree is listed first, and its bodies cannot be read on Server/Data
    // Center.
    api.require_bodies("Downloading Confluence pages or blog posts")?;
    let semaphore = Arc::new(Semaphore::new(params.concurrency));
    let stats = Arc::new(DownloadStats::new());
    let log_entries: Arc<Mutex<Vec<LogEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let manifest_entries: Arc<Mutex<BTreeMap<String, ManifestEntry>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    let timestamp = Timestamp::now().strftime("%Y-%m-%dT%H-%M-%S").to_string();
    let backup_dir = unused_backup_dir(&params.output_dir.join(".backups"), &timestamp);

    let title_filter = params.title_filter.as_ref().map(|s| s.to_lowercase());

    // What earlier runs downloaded here: it steers a resume, and stays in the
    // manifest this run writes.
    let old_manifest = load_manifest(&params.output_dir)?;
    let exporting = params.format == DownloadFormat::Html;
    let (contents, write_contents) = if exporting {
        check_exportable(&params.output_dir, &old_manifest)?;
        html::contents_page(&params.output_dir, &params.on_conflict)
    } else {
        (false, false)
    };

    let config = Arc::new(DownloadConfig {
        ext: params.format.extension().to_string(),
        format: params.format,
        instance_url: params.instance_url.clone(),
        on_conflict: params.on_conflict.clone(),
        output_dir: params.output_dir.clone(),
        backup_dir,
        include_attachments: params.include_attachments,
        read_jira: params.read_jira,
        contents,
        export: OnceLock::new(),
    });

    // Seed the queue. Either one explicit root page or every
    // top-level page in a space.
    let mut queue: VecDeque<PageTask> = VecDeque::new();
    let seeded = async {
        let roots = seed_roots(
            api,
            params.id.as_deref(),
            params.space.as_deref(),
            params.blog,
        )
        .await;
        match params.id.as_deref() {
            Some(id) => {
                let content_type = ConfluenceContentType::from_blog_flag(params.blog);
                api.hint_content_type(roots, content_type, id, params.content_type_hint)
                    .await
            }
            None => roots,
        }
    };
    let roots = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DownloadCancelled {
                pages: 0,
                output_dir: params.output_dir.clone(),
                manifest_error: None,
                moved: None,
            }
            .into());
        }
        roots = seeded => roots?,
    };
    if roots.is_empty() {
        eprintln!("No pages to download.");
        return Ok(Downloaded::default());
    }
    for root in roots {
        let dir = params
            .output_dir
            .join(directory_name(&root.id, &root.title));
        queue.push_back(PageTask {
            id: root.id,
            content_type: root.content_type,
            title: root.title,
            dir,
            depth: 0,
            root_parent_id: root.parent_id.clone(),
            parent_id: root.parent_id,
        });
    }

    // Dropping the set, as when the call is dropped, aborts the tasks.
    let mut handles: JoinSet<()> = JoinSet::new();
    let mut resumed: BTreeSet<String> = BTreeSet::new();
    // Why parts of the tree are missing, for the error that ends the run.
    let mut unlisted: Vec<String> = Vec::new();
    // The pages an HTML export links between, and those of them to download
    // once all are listed.
    let mut exported: Vec<html::ExportedPage> = Vec::new();
    let mut deferred: Vec<(PageTask, ConfluenceContentType, String)> = Vec::new();

    while let Some(task) = queue.pop_front() {
        if cancel.is_cancelled() {
            break;
        }
        // Folders and the like have no page body, but pages can sit below them.
        let Some(body_type) = body_type(&task.content_type) else {
            safe_eprintln!(
                "  Entering {}: {} - {}",
                task.content_type,
                task.id,
                terminal::line(&task.title)
            );
            log_entries.lock().await.push(LogEntry {
                action: "entered".to_string(),
                id: task.id.clone(),
                path: String::new(),
                detail: task.content_type.clone(),
            });
            if let Err(problem) =
                enqueue_children(api, &task, params.max_depth, &mut queue, cancel).await
            {
                record_unlisted(&task, &problem, &stats, &log_entries, &mut unlisted).await;
            }
            continue;
        };

        // Title filter: when present, non-matching pages are skipped
        // (not downloaded) but their children are still enumerated.
        if !title_matches(&title_filter, &task.title) {
            stats.skipped.fetch_add(1, Ordering::Relaxed);
            safe_eprintln!(
                "  Skipped (filter): {} - {}",
                task.id,
                terminal::line(&task.title)
            );
            log_entries.lock().await.push(LogEntry {
                action: "skipped".to_string(),
                id: task.id.clone(),
                path: String::new(),
                detail: "title-filter".to_string(),
            });
            if let Err(problem) =
                enqueue_children(api, &task, params.max_depth, &mut queue, cancel).await
            {
                record_unlisted(&task, &problem, &stats, &log_entries, &mut unlisted).await;
            }
            continue;
        }

        let relative_path = portable_path(
            &task
                .dir
                .strip_prefix(&params.output_dir)
                .unwrap_or(&task.dir)
                .join(format!("index.{}", config.ext))
                .to_string_lossy(),
        );

        // Resume: check manifest for ID-based skip
        let previous = old_manifest.get(&task.id).filter(|_| params.resume);
        let mut in_place = previous.is_some_and(|entry| entry.path == relative_path)
            && params.output_dir.join(&relative_path).is_file()
            && task.dir.join(META_FILE).is_file();
        // An export's page that a failure left without a file or a link it
        // should have is written again.
        let rewrite = in_place
            && exporting
            && !matches!(config.on_conflict, OnConflict::Skip)
            && html::is_incomplete(
                &params.output_dir.join(&relative_path),
                config.include_attachments,
            );
        in_place &= !rewrite;

        if exporting {
            exported.push(html::ExportedPage {
                id: task.id.clone(),
                title: task.title.clone(),
                content_type: body_type,
                path: relative_path.clone(),
                kept: in_place,
            });
        }

        if in_place {
            resumed.insert(task.id.clone());
            stats.skipped.fetch_add(1, Ordering::Relaxed);
            safe_eprintln!(
                "  Skipped (resume): {} - {}",
                task.id,
                terminal::line(&task.title)
            );
            log_entries.lock().await.push(LogEntry {
                action: "skipped".to_string(),
                id: task.id.clone(),
                path: relative_path.clone(),
                detail: "resume".to_string(),
            });
            // Still record in new manifest
            manifest_entries
                .lock()
                .await
                .insert(task.id.clone(), task.manifest_entry(&relative_path));
            // An export does this once its pages are listed.
            if config.include_attachments && !exporting {
                spawn_attachment_restore(
                    &mut handles,
                    api,
                    &semaphore,
                    &stats,
                    &config,
                    &log_entries,
                    &task,
                    body_type,
                );
            }
        } else {
            if let Some(entry) = previous {
                if entry.path != relative_path {
                    // Download to the new path. The page need not have moved:
                    // this run may be rooted elsewhere. The old files are seen
                    // to once every page is in place.
                    safe_eprintln!(
                        "  New path: {} - {} (was: {})",
                        task.id,
                        terminal::line(&task.title),
                        terminal::line(&entry.path)
                    );
                    log_entries.lock().await.push(LogEntry {
                        action: "new-path".to_string(),
                        id: task.id.clone(),
                        path: relative_path.clone(),
                        detail: format!("was: {}", entry.path),
                    });
                } else if rewrite {
                    safe_eprintln!(
                        "  Incomplete: {} - {}",
                        task.id,
                        terminal::line(&task.title)
                    );
                    log_entries.lock().await.push(LogEntry {
                        action: "incomplete".to_string(),
                        id: task.id.clone(),
                        path: relative_path.clone(),
                        detail: "written again".to_string(),
                    });
                } else {
                    safe_eprintln!("  Restoring: {} - {}", task.id, terminal::line(&task.title));
                    log_entries.lock().await.push(LogEntry {
                        action: "missing".to_string(),
                        id: task.id.clone(),
                        path: relative_path.clone(),
                        detail: "files were removed".to_string(),
                    });
                }
            }
            if !exporting {
                spawn_download(
                    &mut handles,
                    api,
                    &semaphore,
                    &stats,
                    &config,
                    &log_entries,
                    &manifest_entries,
                    &task,
                    body_type,
                    &relative_path,
                );
            }
        }

        if let Err(problem) =
            enqueue_children(api, &task, params.max_depth, &mut queue, cancel).await
        {
            record_unlisted(&task, &problem, &stats, &log_entries, &mut unlisted).await;
        }
        if exporting {
            deferred.push((task, body_type, relative_path));
        }
    }

    if exporting && !cancel.is_cancelled() {
        // The set is this run's, so it cannot have been set.
        let _ = config.export.set(html::ExportSet::new(exported));
        for (task, body_type, relative_path) in deferred {
            if !resumed.contains(&task.id) {
                spawn_download(
                    &mut handles,
                    api,
                    &semaphore,
                    &stats,
                    &config,
                    &log_entries,
                    &manifest_entries,
                    &task,
                    body_type,
                    &relative_path,
                );
            } else if config.include_attachments {
                spawn_attachment_restore(
                    &mut handles,
                    api,
                    &semaphore,
                    &stats,
                    &config,
                    &log_entries,
                    &task,
                    body_type,
                );
            }
        }
    }

    // A listing cancelled on the last item leaves its children out.
    let mut cancelled = cancel.is_cancelled();
    if cancelled {
        handles.abort_all();
    }
    // Await all download tasks, or abort them when the run is cancelled.
    loop {
        let joined = tokio::select! {
            biased;
            () = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                handles.abort_all();
                continue;
            }
            joined = handles.join_next() => joined,
        };
        match joined {
            None => break,
            Some(Err(e)) if !e.is_cancelled() => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                safe_eprintln!("  FAILED: a download task stopped: {e}");
            }
            Some(_) => {}
        }
    }

    // A cancelled run, too, leaves no link to a page it did not write.
    let relink_error = html::relink_missing(&config).err();

    // Write manifest
    let manifest = manifest_entries.lock().await.clone();
    let saved_manifest = save_manifest(
        &config,
        &params.output_dir,
        &old_manifest,
        &manifest,
        params.resume,
    )
    .await;
    let mut contents_path = None;
    let mut contents_error = None;
    if let (true, Ok(saved), Some(set)) = (write_contents, &saved_manifest, config.export.get()) {
        let backup_dir =
            matches!(config.on_conflict, OnConflict::Backup).then_some(config.backup_dir.as_path());
        match html::write_contents(&params.output_dir, backup_dir, saved, set) {
            Ok(written) => {
                if let Some(copy) = written.backup {
                    log_entries.lock().await.push(LogEntry {
                        action: "clobbered".to_string(),
                        id: "contents".to_string(),
                        path: html::HTML_FILE.to_string(),
                        detail: format!("backup: {}", copy.display()),
                    });
                }
                contents_path = Some(written.path);
            }
            Err(error) => contents_error = Some(error),
        }
    } else if exporting && !contents {
        warnings::report(format!(
            "{} is not the contents page of an export, so it is left as it is and none is written",
            params.output_dir.join(html::HTML_FILE).display()
        ));
    }
    let manifest_error = saved_manifest.err();

    // Only a manifest that records the new paths lets the old files go.
    let old_copies = if manifest_error.is_none() {
        let saved = saved_attachments(&log_entries.lock().await);
        old_copies::retire_old_copies(&config, &old_manifest, &manifest, &saved).await
    } else {
        Vec::new()
    };
    for copy in &old_copies {
        for line in copy.progress() {
            safe_eprintln!("{line}");
        }
        log_entries.lock().await.push(old_copy_log_entry(copy));
    }

    // Write log
    let entries = log_entries.lock().await;
    write_log(&params.output_dir, &timestamp, &entries, &stats, cancelled);

    // Summary
    let downloaded = stats.downloaded.load(Ordering::Relaxed);
    let skipped = stats.skipped.load(Ordering::Relaxed);
    let clobbered = stats.clobbered.load(Ordering::Relaxed);
    let failed = stats.failed.load(Ordering::Relaxed);

    let outcome = if cancelled { "Cancelled" } else { "Done" };
    safe_eprintln!(
            "\n{outcome}. Downloaded: {downloaded}, Clobbered: {clobbered}, Skipped: {skipped}, Failed: {failed}"
        );

    let images_left_out = stats.images_left_out.load(Ordering::Relaxed);
    if let Some(path) = &contents_path {
        safe_eprintln!("Open {} in a browser.", path.display());
    }
    if images_left_out > 0 {
        let how = if config.include_attachments {
            ""
        } else {
            " Pass --include-attachments to save the images attached to pages."
        };
        safe_eprintln!(
            "{images_left_out} image(s) are not shown from the export, and are a link or a \
             name instead.{how}"
        );
    }

    // A run that fails returns no old copies, so its error says that files
    // were moved.
    let moved = moved_note(&config, &old_copies);

    // What finished is in the manifest; whatever else went wrong is moot.
    if cancelled {
        return Err(DownloadCancelled {
            pages: manifest.len(),
            output_dir: params.output_dir.clone(),
            manifest_error: manifest_error.map(|e| format!("{e:#}")),
            moved,
        }
        .into());
    }

    let attachments_failed = stats.attachments_failed.load(Ordering::Relaxed);
    let mut problems = Vec::new();
    if failed > 0 {
        problems.push(format!("{failed} page(s) failed to download"));
    }
    if let Some(error) = manifest_error {
        problems.push(format!("the manifest could not be written: {error:#}"));
    }
    if let Some(error) = contents_error {
        problems.push(format!("the contents page could not be written: {error:#}"));
    }
    if let Some(error) = relink_error {
        problems.push(format!(
            "links to pages that are not there could not be pointed at the site: {error:#}"
        ));
    }
    if attachments_failed > 0 {
        problems.push(format!(
            "{attachments_failed} attachment download(s) or listing(s) failed"
        ));
    }
    if !unlisted.is_empty() {
        let shown = unlisted.len().min(MAX_REPORTED_PROBLEMS);
        let mut detail = unlisted[..shown].join("; ");
        if unlisted.len() > shown {
            detail.push_str(&format!("; and {} more", unlisted.len() - shown));
        }
        problems.push(format!(
            "the children of {} item(s) could not be listed, so anything below them is missing \
             ({detail})",
            unlisted.len()
        ));
    }
    if !problems.is_empty() {
        anyhow::bail!(
            "Download incomplete: {}. See {} for each failure.{}",
            problems.join("; "),
            params.output_dir.join("download.log").display(),
            moved.map(|note| format!(" {note}")).unwrap_or_default()
        );
    }

    Ok(Downloaded {
        pages: manifest,
        old_copies,
        resumed,
        contents: contents_path,
        images_left_out,
    })
}

/// Refuses an HTML export into a directory that holds pages downloaded as
/// markdown or ADF: the manifest would record the export's files in their
/// place, and a `confluence push` of the directory would create those pages
/// again.
fn check_exportable(output_dir: &Path, manifest: &BTreeMap<String, ManifestEntry>) -> Result<()> {
    let holds_source = manifest
        .values()
        .any(|entry| !entry.path.ends_with(".html") && output_dir.join(&entry.path).is_file());
    if holds_source {
        anyhow::bail!(
            "{} holds pages downloaded as JFM or ADF, which an HTML export would take the place \
             of in {MANIFEST_FILE}. Export into another directory with --output-dir (MCP: \
             `output_dir`).",
            output_dir.display()
        );
    }
    Ok(())
}

/// Says that old files were moved, if any of `old_copies` were.
fn moved_note(config: &DownloadConfig, old_copies: &[OldCopy]) -> Option<String> {
    let moved = old_copies
        .iter()
        .filter(|copy| copy.moved_to.is_some())
        .count();
    (moved > 0).then(|| {
        format!(
            "Old files of {moved} renamed or moved page(s) were moved under {}; download.log \
             lists them.",
            config.backup_dir.display()
        )
    })
}

/// The attachment files that `entries` record this run as having saved.
fn saved_attachments(entries: &[LogEntry]) -> HashSet<PathBuf> {
    entries
        .iter()
        .filter(|entry| entry.action == ATTACHMENT_SAVED)
        .map(|entry| PathBuf::from(&entry.path))
        .collect()
}

/// The `download.log` entry for what became of a page's old copy.
fn old_copy_log_entry(copy: &OldCopy) -> LogEntry {
    let mut detail = Vec::new();
    if let Some(moved_to) = &copy.moved_to {
        detail.push(format!("to: {moved_to}"));
        if !copy.left.is_empty() {
            detail.push(format!("still there: {}", copy.left.join(", ")));
        }
    }
    detail.extend(copy.reason.clone());
    LogEntry {
        action: if copy.moved_to.is_some() {
            "old-moved"
        } else {
            "old-left"
        }
        .to_string(),
        id: copy.id.clone(),
        path: copy.path.clone(),
        detail: detail.join("; "),
    }
}

/// The record of downloaded pages in the output directory.
const MANIFEST_FILE: &str = "manifest.json";

/// The directory part of a manifest path.
fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// The metadata file beside each downloaded page.
const META_FILE: &str = "meta.json";

/// The directory beside a page's content file that holds its attachments.
const ATTACHMENTS_DIR: &str = "attachments";

/// The `download.log` action for an attachment file a run saved.
const ATTACHMENT_SAVED: &str = "attachment";

/// How many unlisted items the final error describes.
const MAX_REPORTED_PROBLEMS: usize = 5;

/// Records that the children of `task` could not be listed.
async fn record_unlisted(
    task: &PageTask,
    problem: &anyhow::Error,
    stats: &DownloadStats,
    log_entries: &Mutex<Vec<LogEntry>>,
    unlisted: &mut Vec<String>,
) {
    stats.unlisted.fetch_add(1, Ordering::Relaxed);
    safe_eprintln!(
        "  FAILED to list children of {} ({}): {problem:#}",
        task.id,
        terminal::line(&task.title)
    );
    log_entries.lock().await.push(LogEntry {
        action: "children-failed".to_string(),
        id: task.id.clone(),
        path: String::new(),
        detail: format!("{problem:#}"),
    });
    unlisted.push(format!("{} {:?}: {problem:#}", task.id, task.title));
}

/// A candidate root for seeding the download queue.
#[derive(Debug)]
struct RootPage {
    id: String,
    content_type: String,
    title: String,
    parent_id: Option<String>,
}

/// Refuses a blog post download that also names a space: a blog post is
/// downloaded on its own, by its ID.
pub fn check_blog_source(blog: bool, space: Option<&str>) -> Result<()> {
    if blog && space.is_some() {
        anyhow::bail!(
            "A blog post is downloaded by its ID: a space cannot be given with a blog post"
        );
    }
    Ok(())
}

/// Resolves the starting set of content. Either a single root page ID
/// is given, or a space key from which everything top-level is used, or
/// (with `blog`) a single blog post ID.
async fn seed_roots(
    api: &ConfluenceApi,
    id: Option<&str>,
    space: Option<&str>,
    blog: bool,
) -> Result<Vec<RootPage>> {
    if blog {
        check_blog_source(blog, space)?;
        let id = id.context("a blog post ID must be provided")?;
        safe_eprintln!("Fetching blog post {id}...");
        let post = api
            .content(ConfluenceContentType::BlogPost)
            .get_content(id)
            .await?;
        return Ok(vec![RootPage {
            content_type: ConfluenceContentType::BlogPost.as_str().to_string(),
            id: post.id,
            title: post.title,
            parent_id: None,
        }]);
    }
    if let Some(space_key) = space {
        safe_eprintln!("Listing the top level of space {space_key}...");
        let roots = api.get_space_roots(space_key).await?;
        safe_eprintln!("Found {} root item(s) in space {space_key}.", roots.len());
        return Ok(roots
            .into_iter()
            .map(|p| RootPage {
                id: p.id,
                content_type: p.content_type,
                title: p.title,
                parent_id: None,
            })
            .collect());
    }

    let id = id.context("either a page ID or --space must be provided")?;
    safe_eprintln!("Fetching root page {id}...");
    let root = match api.get_content(id).await {
        Ok(root) => root,
        // The ID may be a folder's, or another container's.
        Err(error) => {
            let Some(container) = api.find_container(id, &error).await? else {
                return Err(error);
            };
            return Ok(vec![RootPage {
                id: container.id,
                content_type: container.content_type,
                title: container.title,
                parent_id: container.parent_id,
            }]);
        }
    };
    Ok(vec![RootPage {
        parent_id: metadata_parent_id(&root.metadata),
        content_type: PAGE_CONTENT_TYPE.to_string(),
        id: root.id,
        title: root.title,
    }])
}

/// Extracts the parent page ID from a content metadata variant.
///
/// Only the Confluence variant carries a parent page reference; any other
/// variant returns `None`.
fn metadata_parent_id(metadata: &crate::atlassian::api::ContentMetadata) -> Option<String> {
    match metadata {
        crate::atlassian::api::ContentMetadata::Confluence { parent_id, .. } => parent_id.clone(),
        crate::atlassian::api::ContentMetadata::Jira { .. } => None,
    }
}

/// The type of content whose body a task with `content_type` downloads, or
/// `None` for a folder or other container, which has no body.
fn body_type(content_type: &str) -> Option<ConfluenceContentType> {
    [ConfluenceContentType::Page, ConfluenceContentType::BlogPost]
        .into_iter()
        .find(|known| known.as_str() == content_type)
}

/// Fetches an item's children and enqueues them.
///
/// A failure is returned rather than raised, so that the rest of the tree is
/// still downloaded before the run is reported as incomplete. When `cancel`
/// fires, the listing is abandoned and nothing is enqueued.
async fn enqueue_children(
    api: &ConfluenceApi,
    task: &PageTask,
    max_depth: u32,
    queue: &mut VecDeque<PageTask>,
    cancel: &CancellationToken,
) -> Result<()> {
    if max_depth > 0 && task.depth >= max_depth {
        return Ok(());
    }
    // A blog post has no children.
    if body_type(&task.content_type) == Some(ConfluenceContentType::BlogPost) {
        return Ok(());
    }
    let children = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(()),
        children = api.get_children_of(&task.id, &task.content_type) => children?,
    };
    for child in children {
        queue.push_back(child_to_task(child, task));
    }
    Ok(())
}

/// Converts a `ChildPage` into a `PageTask` under the parent's directory.
fn child_to_task(child: ChildPage, parent: &PageTask) -> PageTask {
    let dir = parent.dir.join(directory_name(&child.id, &child.title));
    PageTask {
        id: child.id,
        content_type: child.content_type,
        title: child.title,
        dir,
        depth: parent.depth + 1,
        parent_id: Some(parent.id.clone()),
        root_parent_id: parent.root_parent_id.clone(),
    }
}

/// The directory an item's files go in, a single path component whatever the
/// server sent.
fn directory_name(id: &str, title: &str) -> String {
    format!("{}-{}", id_component(id), slugify(title))
}

/// Returns true when the page title matches the optional title filter.
///
/// An absent filter matches everything; a present filter does a
/// case-insensitive substring match.
fn title_matches(filter: &Option<String>, title: &str) -> bool {
    match filter {
        None => true,
        Some(needle) => title.to_lowercase().contains(needle),
    }
}

/// Spawns a download task for a page or blog post.
#[allow(clippy::too_many_arguments)]
fn spawn_download(
    handles: &mut JoinSet<()>,
    api: &Arc<ConfluenceApi>,
    semaphore: &Arc<Semaphore>,
    stats: &Arc<DownloadStats>,
    config: &Arc<DownloadConfig>,
    log_entries: &Arc<Mutex<Vec<LogEntry>>>,
    manifest_entries: &Arc<Mutex<BTreeMap<String, ManifestEntry>>>,
    task: &PageTask,
    content_type: ConfluenceContentType,
    relative_path: &str,
) {
    let api_clone = Arc::clone(api);
    let sem_clone = Arc::clone(semaphore);
    let stats_clone = Arc::clone(stats);
    let config_clone = Arc::clone(config);
    let log_clone = Arc::clone(log_entries);
    let manifest_clone = Arc::clone(manifest_entries);
    let task_id = task.id.clone();
    let task_title = task.title.clone();
    let task_dir = task.dir.clone();
    let task_parent = task.parent_id.clone();
    let rel_path = relative_path.to_string();
    let entry = task.manifest_entry(relative_path);

    let work = async move {
        let Ok(_permit) = sem_clone.acquire().await else {
            return;
        };
        let outcome = download_page(
            &api_clone,
            content_type,
            &task_id,
            &task_title,
            &task_dir,
            &task_parent,
            &config_clone,
            &stats_clone,
            &log_clone,
            &rel_path,
        )
        .await;

        if outcome == PageOutcome::Failed {
            return;
        }
        manifest_clone.lock().await.insert(task_id.clone(), entry);
        // Fetch attachment binaries beside the page content. They come after
        // the manifest entry, so a run cancelled while they download still
        // lists the page. A failure leaves the page in place and is counted
        // against the run.
        // An HTML export has saved them already, to link to what it saved.
        if config_clone.include_attachments && outcome != PageOutcome::Exported {
            if config_clone.format == DownloadFormat::Html {
                // A page that shows one of them may have saved them already.
                html::attachments_of(
                    &api_clone,
                    &config_clone,
                    &task_id,
                    &stats_clone,
                    &log_clone,
                )
                .await;
                return;
            }
            let attachments = download_page_attachments(
                &api_clone,
                content_type,
                &task_id,
                &task_title,
                &task_dir,
                &config_clone,
                &config_clone.on_conflict,
                &log_clone,
            )
            .await;
            stats_clone
                .attachments_failed
                .fetch_add(attachments.failures, Ordering::Relaxed);
        }
    };
    // Its HTTP stays linked to the invocation (rust-works/jiraiya#406).
    handles.spawn(request_log::with_current_context(work));
}

/// Spawns a task that downloads whichever attachments of an already downloaded
/// page or blog post are missing.
#[allow(clippy::too_many_arguments)]
fn spawn_attachment_restore(
    handles: &mut JoinSet<()>,
    api: &Arc<ConfluenceApi>,
    semaphore: &Arc<Semaphore>,
    stats: &Arc<DownloadStats>,
    config: &Arc<DownloadConfig>,
    log_entries: &Arc<Mutex<Vec<LogEntry>>>,
    task: &PageTask,
    content_type: ConfluenceContentType,
) {
    let api = Arc::clone(api);
    let semaphore = Arc::clone(semaphore);
    let stats = Arc::clone(stats);
    let config = Arc::clone(config);
    let log_entries = Arc::clone(log_entries);
    let (id, title, dir) = (task.id.clone(), task.title.clone(), task.dir.clone());

    let work = async move {
        let Ok(_permit) = semaphore.acquire().await else {
            return;
        };
        if config.format == DownloadFormat::Html {
            html::attachments_of(&api, &config, &id, &stats, &log_entries).await;
            return;
        }
        let attachments = download_page_attachments(
            &api,
            content_type,
            &id,
            &title,
            &dir,
            &config,
            &OnConflict::Skip,
            &log_entries,
        )
        .await;
        stats
            .attachments_failed
            .fetch_add(attachments.failures, Ordering::Relaxed);
    };
    // Its HTTP stays linked to the invocation (rust-works/jiraiya#406).
    handles.spawn(request_log::with_current_context(work));
}

/// What became of the download of one page or blog post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageOutcome {
    /// Nothing is recorded for it.
    Failed,
    /// It was written, or left in place by `skip`. Its attachments are still to
    /// be downloaded, if asked for.
    Present,
    /// It was written as part of an HTML export, and its attachments with it.
    Exported,
}

/// Downloads a single page or blog post, without its attachments unless it is
/// one of an HTML export. The caller downloads them for
/// [`PageOutcome::Present`], if asked.
#[allow(clippy::too_many_arguments)]
async fn download_page(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    title: &str,
    dir: &Path,
    parent_id: &Option<String>,
    config: &DownloadConfig,
    stats: &DownloadStats,
    log_entries: &Mutex<Vec<LogEntry>>,
    relative_path: &str,
) -> PageOutcome {
    // The title as the progress lines show it.
    let shown = terminal::line(title);
    let output_path = dir.join(format!("index.{}", config.ext));
    let meta_path = dir.join(META_FILE);
    let meta = PageMeta {
        id: id.to_string(),
        title: title.to_string(),
        parent_id: parent_id.clone(),
    };

    // Handle existing file
    if output_path.exists() {
        match config.on_conflict {
            OnConflict::Skip => {
                stats.skipped.fetch_add(1, Ordering::Relaxed);
                safe_eprintln!("  Skipped (exists): {id} - {shown}");
                log_entries.lock().await.push(LogEntry {
                    action: "skipped".to_string(),
                    id: id.to_string(),
                    path: relative_path.to_string(),
                    detail: "file exists".to_string(),
                });
                // What is missing beside the page is still downloaded: its
                // meta.json here, and its attachments by the caller.
                if !meta_path.exists() {
                    if let Err(e) = write_meta(&meta_path, &meta) {
                        stats.failed.fetch_add(1, Ordering::Relaxed);
                        safe_eprintln!("  FAILED meta.json: {id} - {shown}: {e:#}");
                        return PageOutcome::Failed;
                    }
                }
                return PageOutcome::Present;
            }
            OnConflict::Backup => {
                if let Err(e) = backup_file(&output_path, &config.backup_dir, relative_path).await {
                    stats.failed.fetch_add(1, Ordering::Relaxed);
                    safe_eprintln!("  FAILED backup: {id} - {shown}: {e}");
                    log_entries.lock().await.push(LogEntry {
                        action: "failed".to_string(),
                        id: id.to_string(),
                        path: relative_path.to_string(),
                        detail: format!("backup failed: {e}"),
                    });
                    return PageOutcome::Failed;
                }
                stats.clobbered.fetch_add(1, Ordering::Relaxed);
                let backup_path = join_portable(&config.backup_dir, relative_path);
                log_entries.lock().await.push(LogEntry {
                    action: "clobbered".to_string(),
                    id: id.to_string(),
                    path: relative_path.to_string(),
                    detail: format!("backup: {}", backup_path.display()),
                });
            }
            OnConflict::Overwrite => {
                // Overwrite without backup — no special action
            }
        }
    }

    let content = match config.format {
        DownloadFormat::Html => html::compose(api, content_type, id, config, stats, log_entries)
            .await
            .map(|page| {
                stats
                    .images_left_out
                    .fetch_add(page.images_left_out, Ordering::Relaxed);
                (page.html, page.links)
            }),
        DownloadFormat::Jfm | DownloadFormat::Adf => source_content(api, content_type, id, config)
            .await
            .map(|source| (source, Vec::new())),
    };
    let (content, links) = match content {
        Ok(content) => content,
        Err(e) => {
            stats.failed.fetch_add(1, Ordering::Relaxed);
            safe_eprintln!("  FAILED: {id} - {shown}: {e}");
            log_entries.lock().await.push(LogEntry {
                action: "failed".to_string(),
                id: id.to_string(),
                path: relative_path.to_string(),
                detail: format!("{e}"),
            });
            return PageOutcome::Failed;
        }
    };

    // Create directory
    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        stats.failed.fetch_add(1, Ordering::Relaxed);
        safe_eprintln!("  FAILED: {id} - {shown}: {e}");
        return PageOutcome::Failed;
    }

    // Write content file
    if let Err(e) = replace_file(&output_path, content.as_bytes()) {
        stats.failed.fetch_add(1, Ordering::Relaxed);
        safe_eprintln!("  FAILED: {id} - {shown}: {e}");
        return PageOutcome::Failed;
    }
    // Recorded with no `.await` since the write, so a cancelled run knows of
    // every page it wrote.
    if let Some(set) = config.export.get() {
        set.wrote(id, links);
    }

    // Write meta.json
    if let Err(e) = write_meta(&meta_path, &meta) {
        // meta.json failure = page failure (don't record in manifest)
        stats.failed.fetch_add(1, Ordering::Relaxed);
        safe_eprintln!("  FAILED meta.json: {id} - {shown}: {e:#}");
        return PageOutcome::Failed;
    }

    stats.downloaded.fetch_add(1, Ordering::Relaxed);
    safe_eprintln!("  Downloaded: {id} - {shown}");
    log_entries.lock().await.push(LogEntry {
        action: "downloaded".to_string(),
        id: id.to_string(),
        path: relative_path.to_string(),
        detail: String::new(),
    });

    if config.format == DownloadFormat::Html {
        PageOutcome::Exported
    } else {
        PageOutcome::Present
    }
}

/// The content file of a page or blog post as JFM or ADF: its source.
async fn source_content(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    config: &DownloadConfig,
) -> Result<String> {
    let item = api.content(content_type).get_content(id).await?;
    Ok(match config.format {
        DownloadFormat::Adf => {
            serde_json::to_string_pretty(&item.body_adf.unwrap_or(serde_json::Value::Null))?
        }
        DownloadFormat::Jfm | DownloadFormat::Html => {
            content_item_to_document(&item, &config.instance_url)?.render()?
        }
    })
}

/// Writes a page's `meta.json`.
fn write_meta(path: &Path, meta: &PageMeta) -> Result<()> {
    let json = serde_json::to_string_pretty(meta).context("Failed to serialize page metadata")?;
    replace_file(path, json.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// What downloading the attachments of a page or blog post came to.
#[derive(Debug, Default)]
struct Attachments {
    /// Attachments, or the listing of them, that failed.
    failures: usize,
    /// The attachment files in place.
    files: Vec<html::SavedAttachment>,
}

/// Downloads every attachment on a page or blog post into `dir/attachments/`,
/// treating a file already there as `on_conflict` says.
///
/// Every attachment is tried. Failures are logged and counted.
#[allow(clippy::too_many_arguments)]
async fn download_page_attachments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    title: &str,
    dir: &Path,
    config: &DownloadConfig,
    on_conflict: &OnConflict,
    log_entries: &Mutex<Vec<LogEntry>>,
) -> Attachments {
    let failed = |failures: usize| Attachments {
        failures,
        files: Vec::new(),
    };
    // The title as the progress lines show it.
    let shown = terminal::line(title);
    // Pages download side by side, so each line about an attachment says whose
    // it is.
    let owner = format!("of {id} - {shown}");
    let attachments = match drain_attachments(api, content_type, id).await {
        Ok(list) => list,
        Err(e) => {
            safe_eprintln!("  WARNING: failed to list attachments of {id} - {shown}: {e}");
            log_entries.lock().await.push(LogEntry {
                action: "attachment-failed".to_string(),
                id: id.to_string(),
                path: String::new(),
                detail: format!("list failed: {e}"),
            });
            return failed(1);
        }
    };
    if attachments.is_empty() {
        return Attachments::default();
    }

    let att_dir = dir.join(ATTACHMENTS_DIR);
    if let Err(e) = tokio::fs::create_dir_all(&att_dir).await {
        safe_eprintln!("  WARNING: failed to create the attachments dir {owner}: {e}");
        return failed(attachments.len());
    }

    let destinations = attachment_destinations(
        &att_dir,
        attachments
            .iter()
            .map(|att| (att.title.as_str(), att.id.as_str())),
    );
    let mut written: Vec<PathBuf> = Vec::new();
    let mut files = Vec::new();
    let mut failures = 0;
    for (att, destination) in attachments.iter().zip(destinations) {
        let dest = unwritten_destination(&destination, &att.id, &written);
        let exists = holds_a_file(&dest);
        let log = |action: &str, detail: String| LogEntry {
            action: action.to_string(),
            id: att.id.clone(),
            path: dest.to_string_lossy().to_string(),
            detail,
        };
        if exists && matches!(on_conflict, OnConflict::Skip) {
            let entry = log("attachment-skipped", "file exists".to_string());
            log_entries.lock().await.push(entry);
            written.push(dest.clone());
            files.extend(html::SavedAttachment::new(att, &dest));
            continue;
        }
        let bytes = match api.download_attachment_bytes(att).await {
            Ok(bytes) => bytes,
            Err(e) => {
                // With its causes: a draft's 404 is under why it could not
                // be asked for as one.
                safe_eprintln!(
                    "  WARNING: failed to download attachment {} ({owner}): {e:#}",
                    terminal::line(&att.title)
                );
                failures += 1;
                let entry = log("attachment-failed", format!("{e:#}"));
                log_entries.lock().await.push(entry);
                continue;
            }
        };
        // Only a file whose content is about to change needs keeping.
        if exists
            && matches!(on_conflict, OnConflict::Backup)
            && std::fs::read(&dest).map_or(true, |old| old != bytes)
        {
            let relative = backup_relative_path(config, &dest);
            match backup_file(&dest, &config.backup_dir, &relative).await {
                Ok(()) => {
                    let backup_path = config.backup_dir.join(&relative);
                    let entry = log("clobbered", format!("backup: {}", backup_path.display()));
                    log_entries.lock().await.push(entry);
                }
                Err(e) => {
                    safe_eprintln!(
                        "  WARNING: failed to back up attachment {} ({owner}): {e:#}",
                        terminal::line(&att.title)
                    );
                    failures += 1;
                    let entry = log("attachment-failed", format!("backup failed: {e:#}"));
                    log_entries.lock().await.push(entry);
                    continue;
                }
            }
        }
        let entry = match replace_file(&dest, &bytes) {
            Ok(()) => {
                safe_eprintln!("{}", attachment_line(att, &owner));
                written.push(dest.clone());
                files.extend(html::SavedAttachment::new(att, &dest));
                log(ATTACHMENT_SAVED, String::new())
            }
            Err(e) => {
                safe_eprintln!(
                    "  WARNING: failed to write attachment {} ({owner}): {e}",
                    terminal::line(&att.title)
                );
                failures += 1;
                log("attachment-failed", format!("{e}"))
            }
        };
        log_entries.lock().await.push(entry);
    }
    Attachments { failures, files }
}

/// The progress line for a saved attachment. `owner` names the page or blog
/// post it is of.
fn attachment_line(attachment: &ConfluenceAttachment, owner: &str) -> String {
    format!(
        "    Attachment: {} - {} ({owner})",
        attachment.id,
        terminal::line(&attachment.title)
    )
}

/// Where under the backup directory the copy of `file` goes: its path below the
/// output directory.
fn backup_relative_path(config: &DownloadConfig, file: &Path) -> String {
    file.strip_prefix(&config.output_dir)
        .unwrap_or(file)
        .to_string_lossy()
        .into_owned()
}

/// Drains every page of a page's or blog post's attachment list into one
/// vector.
async fn drain_attachments(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> Result<Vec<ConfluenceAttachment>> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = api
            .list_attachments_of(content_type, page_id, cursor.as_deref(), 100)
            .await?;
        all.extend(page.results);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    Ok(all)
}

/// The directory under `backups` for the run at `timestamp`, which no earlier
/// run has, so that runs within one second keep their own copies.
fn unused_backup_dir(backups: &Path, timestamp: &str) -> PathBuf {
    let mut dir = backups.join(timestamp);
    let mut run = 1;
    while dir.exists() {
        run += 1;
        dir = backups.join(format!("{timestamp}-{run}"));
    }
    dir
}

/// Backs up a file before overwriting it.
async fn backup_file(source: &Path, backup_dir: &Path, relative_path: &str) -> Result<()> {
    let dest = join_portable(backup_dir, relative_path);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("Failed to create backup directory")?;
    }
    tokio::fs::copy(source, &dest)
        .await
        .context("Failed to copy file to backup")?;
    Ok(())
}

/// `path`, a page's path below the output directory, as the manifest records
/// it: separated by `/` on every platform, so that a manifest written on
/// Windows resumes elsewhere and the reverse.
///
/// A `\` can only be a Windows separator here: the directory names are
/// [`id_component`]s and [`slugify`]d titles, which never contain one.
/// Windows accepts `/`, so the result still joins onto the output directory
/// there.
fn portable_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// `base` joined with each `/`-separated part of `portable`, so that the path
/// is shown with the platform's separator throughout.
fn join_portable(base: &Path, portable: &str) -> PathBuf {
    portable
        .split('/')
        .fold(base.to_path_buf(), |path, part| path.join(part))
}

/// The manifest in `output_dir`, or `None` if there is none: no file of that
/// name, or one that holds something else.
///
/// The file is read where it is, following no link (rust-works/jiraiya#518),
/// as `confluence push` reads its own.
///
/// Its paths are read as [`portable_path`]s, so an entry an earlier version
/// wrote on Windows, with `\`, matches the page it names.
///
/// # Errors
///
/// When `manifest.json` is a symbolic link or not a regular file, or cannot be
/// read.
fn read_manifest(output_dir: &Path) -> Result<Option<BTreeMap<String, ManifestEntry>>> {
    let Some(resolved) = locate_manifest(output_dir)? else {
        return Ok(None);
    };
    let text = match read_resolved_to_string(&resolved) {
        Ok(text) => text,
        // Not text, so someone else's file.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
        Err(e) => {
            let path = output_dir.join(MANIFEST_FILE);
            return Err(e).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let Ok(mut manifest) = serde_json::from_str::<BTreeMap<String, ManifestEntry>>(&text) else {
        return Ok(None);
    };
    for entry in manifest.values_mut() {
        entry.path = portable_path(&entry.path);
    }
    Ok(Some(manifest))
}

/// Loads an existing manifest from the output directory: empty if there is
/// none. Fails as [`read_manifest`] does.
fn load_manifest(output_dir: &Path) -> Result<BTreeMap<String, ManifestEntry>> {
    Ok(read_manifest(output_dir)?.unwrap_or_default())
}

/// Writes the manifest of a finished run: this run's `entries`, and those of
/// `previous` runs for other pages whose files are still there.
///
/// A `manifest.json` that is not one of these is someone else's file, or a
/// damaged one, so it is backed up first, with a warning that says, for a
/// `resume`, that nothing was resumed from it.
async fn save_manifest(
    config: &DownloadConfig,
    output_dir: &Path,
    previous: &BTreeMap<String, ManifestEntry>,
    entries: &BTreeMap<String, ManifestEntry>,
    resume: bool,
) -> Result<BTreeMap<String, ManifestEntry>> {
    // Nothing may have been written, as when a filter matches no page.
    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("Failed to create {}", output_dir.display()))?;
    let path = output_dir.join(MANIFEST_FILE);
    // Read first: a link put there during the run is not copied either.
    if read_manifest(output_dir)?.is_none() && holds_a_file(&path) {
        backup_file(&path, &config.backup_dir, MANIFEST_FILE).await?;
        let not_resumed = if resume {
            ", so no page was skipped by resume"
        } else {
            ""
        };
        warnings::report(format!(
            "{} was not a download manifest{not_resumed}; it is backed up under {}",
            path.display(),
            config.backup_dir.display()
        ));
    }
    let mut manifest: BTreeMap<String, ManifestEntry> = previous
        .iter()
        .filter(|(_, entry)| output_dir.join(&entry.path).is_file())
        .map(|(id, entry)| (id.clone(), entry.clone()))
        .collect();
    manifest.extend(entries.clone());
    write_manifest(output_dir, &manifest)?;
    Ok(manifest)
}

/// Writes the manifest to the output directory.
fn write_manifest(output_dir: &Path, manifest: &BTreeMap<String, ManifestEntry>) -> Result<()> {
    let path = output_dir.join(MANIFEST_FILE);
    let json = serde_json::to_string_pretty(manifest).context("Failed to serialize manifest")?;
    replace_file(&path, json.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Appends a run block to the download log, one line for each entry.
fn write_log(
    output_dir: &Path,
    timestamp: &str,
    entries: &[LogEntry],
    stats: &DownloadStats,
    cancelled: bool,
) {
    use std::fmt::Write;
    let path = output_dir.join("download.log");

    let mut buf = String::new();
    let _ = safe_writeln!(buf, "\n=== {timestamp} ===");
    for entry in entries {
        let mut text = format!("[{}]  {}  {}", entry.action, entry.id, entry.path);
        if !entry.detail.is_empty() {
            text.push_str(&format!("  ({})", entry.detail));
        }
        // A path or an error can hold text from the site, which must not add
        // a line of its own or act on a terminal that shows the log
        // (rust-works/jiraiya#587).
        let _ = safe_writeln!(buf, "{}", terminal::line(&text));
    }
    let downloaded = stats.downloaded.load(Ordering::Relaxed);
    let clobbered = stats.clobbered.load(Ordering::Relaxed);
    let skipped = stats.skipped.load(Ordering::Relaxed);
    let failed = stats.failed.load(Ordering::Relaxed);
    let unlisted = stats.unlisted.load(Ordering::Relaxed);
    let attachments_failed = stats.attachments_failed.load(Ordering::Relaxed);
    let mut incomplete = String::new();
    if attachments_failed > 0 {
        let _ = safe_write!(incomplete, ", {attachments_failed} attachment failures");
    }
    if unlisted > 0 {
        let _ = safe_write!(incomplete, ", {unlisted} children not listed");
    }
    // A cancelled run lists only what finished before it stopped.
    let outcome = if cancelled { "cancelled" } else { "done" };
    let _ = safe_writeln!(
        buf,
        "=== {outcome}: {downloaded} downloaded, {clobbered} clobbered, {skipped} skipped, {failed} failed{incomplete} ==="
    );

    // The earlier runs are kept as bytes, so a log with text that is not UTF-8
    // is not lost. Only a regular file is read: a link left at the path (to a
    // file elsewhere, or to nothing) is neither read nor written through, and
    // `replace_file` replaces it (rust-works/jiraiya#978).
    let mut log = match std::fs::symlink_metadata(&path) {
        Ok(entry) if entry.is_file() => std::fs::read(&path).unwrap_or_default(),
        _ => Vec::new(),
    };
    log.extend_from_slice(buf.as_bytes());
    // A log that cannot be written does not fail the download.
    let _ = replace_file(&path, &log);
}

/// Generates a filesystem-safe slug from a page title.
fn slugify(title: &str) -> String {
    let slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();

    let mut result = String::with_capacity(slug.len());
    let mut prev_hyphen = false;
    for c in slug.chars() {
        if c == '-' {
            if !prev_hyphen {
                result.push('-');
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }

    let trimmed = result.trim_matches('-');
    if trimmed.len() > 60 {
        trimmed[..60].trim_end_matches('-').to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;

    // ── slugify ────────────────────────────────────────────────────

    #[test]
    fn slugify_normal_title() {
        assert_eq!(slugify("Team Handbook"), "team-handbook");
    }

    #[test]
    fn slugify_special_characters() {
        assert_eq!(
            slugify("Q1 2026 (Retro) — Summary!"),
            "q1-2026-retro-summary"
        );
    }

    #[test]
    fn slugify_consecutive_hyphens() {
        assert_eq!(slugify("a   b---c"), "a-b-c");
    }

    #[test]
    fn slugify_leading_trailing() {
        assert_eq!(slugify("  hello  "), "hello");
    }

    #[test]
    fn slugify_empty() {
        assert_eq!(slugify(""), "");
    }

    #[test]
    fn slugify_long_title() {
        let long_title = "a".repeat(100);
        let slug = slugify(&long_title);
        assert!(slug.len() <= 60);
    }

    #[test]
    fn slugify_only_special_chars() {
        assert_eq!(slugify("!@#$%"), "");
    }

    #[test]
    fn slugify_unicode() {
        assert_eq!(slugify("日本語テスト"), "");
    }

    // ── file_extension ─────────────────────────────────────────────

    #[test]
    fn extension_jfm() {
        assert_eq!(DownloadFormat::Jfm.extension(), "md");
    }

    #[test]
    fn extension_adf() {
        assert_eq!(DownloadFormat::Adf.extension(), "json");
    }

    // ── OnConflict ─────────────────────────────────────────────────

    #[test]
    fn on_conflict_default_is_backup() {
        assert!(matches!(OnConflict::default(), OnConflict::Backup));
    }

    // ── ManifestEntry ──────────────────────────────────────────────

    #[test]
    fn manifest_entry_serialization() {
        let entry = ManifestEntry {
            title: "Test Page".to_string(),
            path: "12345-test-page/index.json".to_string(),
            parent_id: Some("99999".to_string()),
            root: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("Test Page"));
        assert!(json.contains("parent_id"));
    }

    #[test]
    fn manifest_entry_without_parent() {
        let entry = ManifestEntry {
            title: "Root".to_string(),
            path: "root/index.json".to_string(),
            parent_id: None,
            root: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("parent_id"));
    }

    #[test]
    fn manifest_roundtrip() {
        let mut manifest = BTreeMap::new();
        manifest.insert(
            "12345".to_string(),
            ManifestEntry {
                title: "Page".to_string(),
                path: "12345-page/index.json".to_string(),
                parent_id: None,
                root: None,
            },
        );
        let json = serde_json::to_string_pretty(&manifest).unwrap();
        let restored: BTreeMap<String, ManifestEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored["12345"].title, "Page");
    }

    // ── PageMeta ───────────────────────────────────────────────────

    #[test]
    fn page_meta_serialization() {
        let meta = PageMeta {
            id: "12345".to_string(),
            title: "Full Title With Special Chars (test)".to_string(),
            parent_id: Some("99999".to_string()),
        };
        let json = serde_json::to_string_pretty(&meta).unwrap();
        assert!(json.contains("Full Title With Special Chars (test)"));
    }

    // ── load_manifest ──────────────────────────────────────────────

    #[test]
    fn load_manifest_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = load_manifest(dir.path()).unwrap();
        assert!(manifest.is_empty());
    }

    #[test]
    fn load_manifest_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        std::fs::write(
            &manifest_path,
            r#"{"12345":{"title":"Page","path":"12345-page/index.json"}}"#,
        )
        .unwrap();
        let manifest = load_manifest(dir.path()).unwrap();
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest["12345"].title, "Page");
    }

    #[test]
    fn load_manifest_reads_either_separator_as_slash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("manifest.json"),
            r#"{"1":{"title":"Unix","path":"1-unix/2-child/index.md"},
                "3":{"title":"Windows","path":"3-windows\\4-child\\index.md"}}"#,
        )
        .unwrap();
        let manifest = load_manifest(dir.path()).unwrap();
        assert_eq!(manifest["1"].path, "1-unix/2-child/index.md");
        assert_eq!(manifest["3"].path, "3-windows/4-child/index.md");
    }

    #[test]
    fn portable_path_separates_with_slashes() {
        assert_eq!(portable_path("1-a\\2-b\\index.md"), "1-a/2-b/index.md");
        assert_eq!(portable_path("1-a/2-b/index.md"), "1-a/2-b/index.md");
        // A path joined with the platform's separator, `\` on Windows.
        let joined = Path::new("1-a").join("2-b").join("index.md");
        assert_eq!(portable_path(&joined.to_string_lossy()), "1-a/2-b/index.md");
    }

    #[test]
    fn join_portable_joins_each_part() {
        let base = Path::new("out");
        assert_eq!(
            join_portable(base, "1-a/2-b/index.md"),
            base.join("1-a").join("2-b").join("index.md")
        );
        assert_eq!(
            join_portable(base, "manifest.json"),
            base.join("manifest.json")
        );
    }

    #[test]
    fn load_manifest_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        std::fs::write(&manifest_path, "not json").unwrap();
        let manifest = load_manifest(dir.path()).unwrap();
        assert!(manifest.is_empty());
    }

    #[test]
    fn load_manifest_binary_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("manifest.json"), [0xff, 0xfe]).unwrap();
        assert!(load_manifest(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn load_manifest_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_manifest(&dir.path().join("out")).unwrap().is_empty());
    }

    // Root reads a file whatever its mode says.
    #[cfg(unix)]
    #[test]
    fn load_manifest_unreadable_file_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return;
        }
        let err = load_manifest(dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("Failed to read"), "{err:#}");
    }

    // ── write_manifest ─────────────────────────────────────────────

    #[test]
    fn write_manifest_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = BTreeMap::new();
        manifest.insert(
            "12345".to_string(),
            ManifestEntry {
                title: "Test".to_string(),
                path: "12345-test/index.json".to_string(),
                parent_id: None,
                root: None,
            },
        );
        write_manifest(dir.path(), &manifest).unwrap();
        let content = std::fs::read_to_string(dir.path().join("manifest.json")).unwrap();
        assert!(content.contains("12345"));
    }

    // ── write_log ──────────────────────────────────────────────────

    #[test]
    fn write_log_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let stats = DownloadStats::new();
        stats.downloaded.store(2, Ordering::Relaxed);
        let entries = vec![LogEntry {
            action: "downloaded".to_string(),
            id: "12345".to_string(),
            path: "12345-page/index.json".to_string(),
            detail: String::new(),
        }];
        write_log(dir.path(), "2026-04-12T10-00-00", &entries, &stats, false);
        let content = std::fs::read_to_string(dir.path().join("download.log")).unwrap();
        assert!(content.contains("=== 2026-04-12T10-00-00 ==="));
        assert!(content.contains("[downloaded]"));
        assert!(content.contains("2 downloaded"));
    }

    #[test]
    fn write_log_appends() {
        let dir = tempfile::tempdir().unwrap();
        let stats = DownloadStats::new();
        let entries = vec![];
        write_log(dir.path(), "run1", &entries, &stats, false);
        write_log(dir.path(), "run2", &entries, &stats, true);
        let content = std::fs::read_to_string(dir.path().join("download.log")).unwrap();
        assert!(content.contains("run1"));
        assert!(content.contains("run2"));
        // The second run was cancelled, and its summary says so.
        assert!(content.contains("=== done: 0 downloaded"), "{content}");
        assert!(content.contains("=== cancelled: 0 downloaded"), "{content}");
    }

    #[cfg(unix)]
    #[test]
    fn write_log_replaces_a_symbolic_link_instead_of_writing_through_it() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target.txt");
        std::fs::write(&target, "not a log\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download.log");
        symlink(&target, &log).unwrap();

        write_log(dir.path(), "run1", &[], &DownloadStats::new(), false);

        // The link's target is untouched, and its text is not copied across.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "not a log\n");
        assert!(!std::fs::symlink_metadata(&log).unwrap().is_symlink());
        let content = std::fs::read_to_string(&log).unwrap();
        assert!(content.contains("=== run1 ==="), "{content}");
        assert!(!content.contains("not a log"), "{content}");

        // A later run appends to the regular file that replaced the link.
        write_log(dir.path(), "run2", &[], &DownloadStats::new(), false);
        let content = std::fs::read_to_string(&log).unwrap();
        assert!(
            content.contains("run1") && content.contains("run2"),
            "{content}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "not a log\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_log_replaces_a_dangling_symbolic_link() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("missing.txt");
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download.log");
        symlink(&target, &log).unwrap();

        write_log(dir.path(), "run1", &[], &DownloadStats::new(), false);

        assert!(!target.exists(), "the log was written through the link");
        assert!(std::fs::read_to_string(&log).unwrap().contains("run1"));
    }

    #[test]
    fn write_log_keeps_an_earlier_log_that_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download.log");
        std::fs::write(&log, b"old \xff entry\n").unwrap();

        write_log(dir.path(), "run1", &[], &DownloadStats::new(), false);

        let content = std::fs::read(&log).unwrap();
        assert!(content.starts_with(b"old \xff entry\n"));
        assert!(String::from_utf8_lossy(&content).contains("=== run1 ==="));
    }

    #[test]
    fn write_log_does_not_panic_when_the_log_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the log belongs: the write fails, and the run goes on.
        std::fs::create_dir(dir.path().join("download.log")).unwrap();
        write_log(dir.path(), "run1", &[], &DownloadStats::new(), false);
        assert!(dir.path().join("download.log").is_dir());
    }

    #[test]
    fn write_log_writes_one_safe_line_for_each_entry() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![
            LogEntry {
                action: "attachment-failed".to_string(),
                id: "att\u{1b}[2J-1".to_string(),
                path: "a\u{202e}b.txt".to_string(),
                detail: "HTTP 500\r\n[downloaded]  999  forged\u{7}\u{9b}".to_string(),
            },
            LogEntry {
                action: "moved".to_string(),
                id: "12345".to_string(),
                path: "new/index.md".to_string(),
                detail: String::new(),
            },
        ];
        write_log(dir.path(), "run", &entries, &DownloadStats::new(), false);
        let content = std::fs::read_to_string(dir.path().join("download.log")).unwrap();
        assert_eq!(
            content,
            "\n=== run ===\n\
             [attachment-failed]  att[2J-1  ab.txt  (HTTP 500 [downloaded]  999  forged)\n\
             [moved]  12345  new/index.md\n\
             === done: 0 downloaded, 0 clobbered, 0 skipped, 0 failed ===\n"
        );
    }

    // ── backup_file ────────────────────────────────────────────────

    #[tokio::test]
    async fn backup_file_copies_content() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.txt");
        std::fs::write(&source, "original content").unwrap();

        let backup_dir = dir.path().join(".backups/test");
        backup_file(&source, &backup_dir, "original.txt")
            .await
            .unwrap();

        let backed_up = std::fs::read_to_string(backup_dir.join("original.txt")).unwrap();
        assert_eq!(backed_up, "original content");
    }

    // ── DownloadCommand struct ─────────────────────────────────────

    #[test]
    fn download_command_defaults() {
        let cmd = DownloadCommand {
            id: Some("12345".to_string()),
            blog: false,
            space: None,
            output_dir: PathBuf::from("."),
            format: DownloadFormat::Jfm,
            concurrency: 8,
            max_depth: 0,
            title_filter: None,
            resume: false,
            include_attachments: false,
            on_conflict: OnConflict::Backup,
        };
        assert_eq!(cmd.id.as_deref(), Some("12345"));
        assert!(cmd.space.is_none());
        assert_eq!(cmd.concurrency, 8);
        assert!(!cmd.resume);
        assert!(cmd.title_filter.is_none());
        assert!(matches!(cmd.on_conflict, OnConflict::Backup));
    }

    // ── metadata_parent_id ─────────────────────────────────────────

    #[test]
    fn metadata_parent_id_confluence_some() {
        let meta = crate::atlassian::api::ContentMetadata::Confluence {
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(1),
            parent_id: Some("999".to_string()),
            live_doc: false,
        };
        assert_eq!(metadata_parent_id(&meta).as_deref(), Some("999"));
    }

    #[test]
    fn metadata_parent_id_confluence_none() {
        let meta = crate::atlassian::api::ContentMetadata::Confluence {
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: None,
            version: None,
            parent_id: None,
            live_doc: false,
        };
        assert!(metadata_parent_id(&meta).is_none());
    }

    #[test]
    fn metadata_parent_id_jira() {
        let meta = crate::atlassian::api::ContentMetadata::Jira {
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
        assert!(metadata_parent_id(&meta).is_none());
    }

    // ── DownloadParams::from_command ───────────────────────────────

    #[test]
    fn from_command_copies_all_fields() {
        let cmd = DownloadCommand {
            id: Some("42".to_string()),
            blog: false,
            space: Some("ENG".to_string()),
            output_dir: PathBuf::from("/tmp/out"),
            format: DownloadFormat::Adf,
            concurrency: 4,
            max_depth: 7,
            title_filter: Some("needle".to_string()),
            resume: true,
            include_attachments: true,
            on_conflict: OnConflict::Overwrite,
        };
        let params = DownloadParams::from_command(cmd, "https://org.atlassian.net".to_string());

        assert_eq!(params.id.as_deref(), Some("42"));
        assert_eq!(params.space.as_deref(), Some("ENG"));
        assert_eq!(params.output_dir, PathBuf::from("/tmp/out"));
        assert_eq!(params.concurrency, 4);
        assert_eq!(params.max_depth, 7);
        assert_eq!(params.title_filter.as_deref(), Some("needle"));
        assert!(params.resume);
        assert!(params.include_attachments);
        assert!(matches!(params.format, DownloadFormat::Adf));
        assert!(matches!(params.on_conflict, OnConflict::Overwrite));
        assert_eq!(params.instance_url, "https://org.atlassian.net");
    }

    // ── DownloadCommand::execute ───────────────────────────────────
    //
    // `execute` is a thin shim over `create_client()` + `run_download`
    // (see STYLE-0025), but its body still participates in patch
    // coverage. To cover it we point credentials at a wiremock server
    // that returns 404, then assert the expected error bubbles up.
    //
    // Env vars are process-global, so serialise this test behind a
    // mutex — the same pattern used in `src/atlassian/auth.rs` tests.

    #[tokio::test(flavor = "current_thread")]
    async fn execute_runs_with_env_credentials() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        std::env::set_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL, server.uri());
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN, "t");

        let temp = tempfile::tempdir().unwrap();
        let cmd = DownloadCommand {
            id: Some("99999".to_string()),
            blog: false,
            space: None,
            output_dir: temp.path().to_path_buf(),
            format: DownloadFormat::Jfm,
            concurrency: 1,
            max_depth: 0,
            title_filter: None,
            resume: false,
            include_attachments: false,
            on_conflict: OnConflict::Overwrite,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("404"));

        // Clean up — leaves the process in a known state for any other
        // test that inspects these env vars (all guarded by ENV_MUTEX).
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN);
    }

    // ── title_matches ──────────────────────────────────────────────

    #[test]
    fn title_matches_absent_filter_accepts_all() {
        assert!(title_matches(&None, "anything"));
        assert!(title_matches(&None, ""));
    }

    #[test]
    fn title_matches_exact_substring() {
        let filter = Some("architecture".to_string());
        assert!(title_matches(&filter, "System architecture overview"));
    }

    #[test]
    fn title_matches_case_insensitive() {
        let filter = Some("retro".to_string());
        assert!(title_matches(&filter, "Q1 2026 RETRO Summary"));
    }

    #[test]
    fn title_matches_no_match() {
        let filter = Some("auth".to_string());
        assert!(!title_matches(&filter, "Deployment Guide"));
    }

    #[test]
    fn title_matches_empty_filter_matches_all() {
        let filter = Some(String::new());
        assert!(title_matches(&filter, "anything"));
    }

    // ── child_to_task ──────────────────────────────────────────────

    #[test]
    fn child_to_task_builds_nested_dir() {
        let parent = PageTask {
            content_type: "page".to_string(),
            id: "100".to_string(),
            title: "Parent".to_string(),
            dir: PathBuf::from("out/100-parent"),
            depth: 1,
            parent_id: None,
            root_parent_id: None,
        };
        let child = ChildPage {
            content_type: "page".to_string(),
            id: "200".to_string(),
            title: "Child Page".to_string(),
            status: String::new(),
            parent_id: Some("100".to_string()),
            space_key: None,
        };
        let task = child_to_task(child, &parent);

        assert_eq!(task.id, "200");
        assert_eq!(task.depth, 2);
        assert_eq!(task.parent_id.as_deref(), Some("100"));
        assert_eq!(task.dir, PathBuf::from("out/100-parent/200-child-page"));
    }

    // ── seed_roots ─────────────────────────────────────────────────

    #[tokio::test]
    async fn seed_roots_from_page_id() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let roots = seed_roots(&api, Some("12345"), None, false).await.unwrap();

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].id, "12345");
    }

    #[tokio::test]
    async fn seed_roots_from_space_key() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_no_root_containers(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "AD"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        // The v2 `depth=root` endpoint returns only root pages, so the
        // fixture here mirrors that — the API, not our code, does the
        // filtering.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "111", "title": "Overview"},
                        {"id": "333", "title": "Orphan Root"}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let roots = seed_roots(&api, None, Some("AD"), false).await.unwrap();

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].id, "111");
        assert_eq!(roots[1].id, "333");
    }

    #[tokio::test]
    async fn seed_roots_unknown_space_errors() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = seed_roots(&api, None, Some("NOPE"), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("NOPE"));
    }

    #[tokio::test]
    async fn seed_roots_neither_id_nor_space() {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = seed_roots(&api, None, None, false).await.unwrap_err();
        assert!(err.to_string().contains("page ID or --space"));
    }

    // ── enqueue_children ───────────────────────────────────────────

    #[tokio::test]
    async fn enqueue_children_respects_max_depth() {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let task = PageTask {
            content_type: "page".to_string(),
            id: "100".to_string(),
            title: "Leaf".to_string(),
            dir: PathBuf::from("out/100-leaf"),
            depth: 3,
            parent_id: None,
            root_parent_id: None,
        };
        let mut queue: VecDeque<PageTask> = VecDeque::new();
        enqueue_children(&api, &task, 3, &mut queue, &CancellationToken::new())
            .await
            .unwrap();
        assert!(queue.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn enqueue_children_returns_errors() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("oops"))
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let parent = PageTask {
            content_type: "page".to_string(),
            id: "100".to_string(),
            title: "Parent".to_string(),
            dir: PathBuf::from("out/100-parent"),
            depth: 0,
            parent_id: None,
            root_parent_id: None,
        };
        let mut queue: VecDeque<PageTask> = VecDeque::new();
        let err = enqueue_children(&api, &parent, 0, &mut queue, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        assert!(queue.is_empty());
    }

    // ── DownloadStats ──────────────────────────────────────────────

    #[test]
    fn download_stats_new() {
        let stats = DownloadStats::new();
        assert_eq!(stats.downloaded.load(Ordering::Relaxed), 0);
        assert_eq!(stats.skipped.load(Ordering::Relaxed), 0);
        assert_eq!(stats.clobbered.load(Ordering::Relaxed), 0);
        assert_eq!(stats.failed.load(Ordering::Relaxed), 0);
    }

    // ── run_download ───────────────────────────────────────────────

    /// Mocks the page + space endpoints for a leaf page with no children.
    async fn mock_leaf_page(server: &wiremock::MockServer, id: &str) {
        let page_json = serde_json::json!({
            "id": id,
            "title": "Root Page",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 1},
            "body": {
                "atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                }
            }
        });

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&page_json))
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
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/direct-children"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [], "_links": {}})),
            )
            .mount(server)
            .await;
    }

    /// Default parameters for tests — override the fields you care about.
    pub(super) fn base_params(output_dir: &Path, instance_url: String) -> DownloadParams {
        DownloadParams {
            id: Some("12345".to_string()),
            blog: false,
            content_type_hint: DOWNLOAD_CLI,
            space: None,
            output_dir: output_dir.to_path_buf(),
            format: DownloadFormat::Jfm,
            read_jira: true,
            concurrency: 2,
            max_depth: 0,
            title_filter: None,
            resume: false,
            include_attachments: false,
            on_conflict: OnConflict::Overwrite,
            instance_url,
        }
    }

    pub(super) fn build_arc_api(server: &wiremock::MockServer) -> Arc<ConfluenceApi> {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        Arc::new(ConfluenceApi::new(client))
    }

    #[tokio::test]
    async fn run_download_rejects_zero_concurrency_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            concurrency: 0,
            ..base_params(dir.path(), server.uri())
        };
        let api = build_arc_api(&server);
        let download = run_download(&api, &params);
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), download)
            .await
            .expect("a download with no permits must not hang")
            .unwrap_err();
        assert!(err.to_string().contains("at least 1"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_download_of_a_space_is_refused_on_server_dc_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            id: None,
            space: Some("ENG".to_string()),
            ..base_params(dir.path(), server.uri())
        };
        let client = crate::atlassian::client::AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = Arc::new(ConfluenceApi::new(client));
        let err = run_download(&api, &params).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Downloading Confluence pages or blog posts is not supported"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_download_leaf_page_jfm() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let params = base_params(temp.path(), server.uri());

        assert!(run_download(&api, &params).await.is_ok());
        assert!(temp.path().join("manifest.json").exists());
    }

    #[tokio::test]
    async fn run_download_include_attachments_fetches_binaries() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        // Page "12345" has one attachment.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "att-1",
                        "title": "img.png",
                        "downloadLink": "/download/attachments/12345/img.png"
                    }]
                })),
            )
            .mount(&server)
            .await;
        // Its binary.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/12345/img.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"PNG".to_vec()))
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;

        assert!(run_download(&api, &params).await.is_ok());
        let att = temp.path().join("12345-root-page/attachments/img.png");
        assert_eq!(std::fs::read(&att).unwrap(), b"PNG");
    }

    #[tokio::test]
    async fn run_download_include_attachments_reports_list_failure() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        // Attachment listing fails: the page is kept, the run is incomplete.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;

        let err = run_download(&api, &params).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("1 attachment download(s) or listing(s) failed"),
            "{err}"
        );
        assert!(temp.path().join("12345-root-page/index.md").exists());
        assert!(!temp.path().join("12345-root-page/attachments").exists());
    }

    /// Pages download side by side, so each line about an attachment names its
    /// page (rust-works/jiraiya#505).
    #[test]
    fn an_attachment_line_names_its_page() {
        let attachment: ConfluenceAttachment = ConfluenceAttachment {
            id: "att-1".to_string(),
            title: "a\u{1b}\n.txt".to_string(),
            media_type: None,
            file_size: None,
            download_url: None,
            version: None,
            page_id: None,
            file_id: None,
        };
        assert_eq!(
            attachment_line(&attachment, "of 12345 - Root Page"),
            "    Attachment: att-1 - a .txt (of 12345 - Root Page)"
        );
    }

    // ── download_page_attachments / drain_attachments edge paths ───

    /// A plain (non-`Arc`) API for calling the attachment helpers directly.
    fn build_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        ConfluenceApi::new(client)
    }

    /// [`download_page_attachments`] into the page directory `dir`, replacing
    /// whatever is there.
    async fn fetch_attachments(
        api: &ConfluenceApi,
        id: &str,
        title: &str,
        dir: &Path,
        log: &Mutex<Vec<LogEntry>>,
    ) -> usize {
        let config = DownloadConfig {
            format: DownloadFormat::Jfm,
            ext: "md".to_string(),
            instance_url: String::new(),
            on_conflict: OnConflict::Overwrite,
            output_dir: dir.to_path_buf(),
            backup_dir: dir.join(".backups"),
            include_attachments: true,
            read_jira: true,
            contents: false,
            export: OnceLock::new(),
        };
        download_page_attachments(
            api,
            ConfluenceContentType::Page,
            id,
            title,
            dir,
            &config,
            &config.on_conflict,
            log,
        )
        .await
        .failures
    }

    /// Mocks the v2 attachment-list endpoint for a page with a canned body.
    async fn mock_attachment_list(
        server: &wiremock::MockServer,
        page_id: &str,
        body: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{page_id}/attachments"
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn download_page_attachments_empty_list_is_noop() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(&server, "EMPTY", serde_json::json!({"results": []})).await;

        let api = build_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());

        fetch_attachments(&api, "EMPTY", "Empty Page", temp.path(), &log).await;

        assert!(!temp.path().join("attachments").exists());
        assert!(log.lock().await.is_empty());
    }

    #[tokio::test]
    async fn download_page_attachments_create_dir_failure_is_swallowed() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(
            &server,
            "PG",
            serde_json::json!({"results": [{
                "id": "att-1",
                "title": "img.png",
                "downloadLink": "/download/attachments/PG/img.png"
            }]}),
        )
        .await;

        let api = build_api(&server);
        let temp = tempfile::tempdir().unwrap();
        // Plant a *file* where the `attachments/` directory would go so that
        // `create_dir_all` fails; the helper must swallow it and return.
        std::fs::write(temp.path().join("attachments"), b"not a dir").unwrap();

        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());
        fetch_attachments(&api, "PG", "Page", temp.path(), &log).await;

        assert!(temp.path().join("attachments").is_file());
        assert!(log.lock().await.is_empty());
    }

    #[tokio::test]
    async fn download_page_attachments_write_failure_is_logged() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(
            &server,
            "PG",
            serde_json::json!({"results": [{
                "id": "att-1",
                "title": "blocked",
                "downloadLink": "/download/attachments/PG/blocked"
            }]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/PG/blocked",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"DATA".to_vec()))
            .mount(&server)
            .await;

        let api = build_api(&server);
        let temp = tempfile::tempdir().unwrap();
        // Make the destination path itself a directory so the file write fails
        // *after* a successful download.
        std::fs::create_dir_all(temp.path().join("attachments").join("blocked")).unwrap();

        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());
        fetch_attachments(&api, "PG", "Page", temp.path(), &log).await;

        let entries = log.lock().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, "attachment-failed");
        assert_eq!(entries[0].id, "att-1");
    }

    #[tokio::test]
    async fn download_page_attachments_download_failure_is_logged() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(
            &server,
            "PG",
            serde_json::json!({"results": [{
                "id": "att-1",
                "title": "img.png",
                "downloadLink": "/download/attachments/PG/img.png"
            }]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/PG/img.png",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let api = build_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());
        fetch_attachments(&api, "PG", "Page", temp.path(), &log).await;

        let entries = log.lock().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, "attachment-failed");
        assert!(entries[0].path.ends_with("img.png"));
    }

    /// A draft's 404 sits under why it could not be asked for as a draft's,
    /// and both are recorded (rust-works/jiraiya#649).
    #[tokio::test]
    async fn download_page_attachments_records_both_answers_about_a_draft() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(
            &server,
            "12345",
            serde_json::json!({"results": [{
                "id": "att-1", "title": "a.txt", "pageId": "12345",
                "downloadLink": "/download/attachments/a.txt"
            }]}),
        )
        .await;
        for (path, status, body) in [
            ("/wiki/download/attachments/a.txt", 404, "draft only"),
            ("/wiki/rest/api/content/12345", 403, "no read"),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
        }
        let temp = tempfile::tempdir().unwrap();

        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());

        let failures =
            fetch_attachments(&build_api(&server), "12345", "Page", temp.path(), &log).await;

        assert_eq!(failures, 1);
        let detail = log.lock().await[0].detail.clone();
        assert!(
            detail.contains("no read") && detail.contains("draft only"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn drain_attachments_follows_pagination_cursor() {
        let server = wiremock::MockServer::start().await;
        // First page: one attachment plus a `_links.next` cursor.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/PAGED/attachments",
            ))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-1", "title": "a.png"}],
                    "_links": {"next": "/wiki/api/v2/pages/PAGED/attachments?cursor=PAGE2&limit=100"}
                })),
            )
            .mount(&server)
            .await;
        // Second page (cursor=PAGE2): one more attachment, no further cursor.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/PAGED/attachments",
            ))
            .and(wiremock::matchers::query_param("cursor", "PAGE2"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "att-2", "title": "b.png"}]
                })),
            )
            .mount(&server)
            .await;

        let api = build_api(&server);
        let all = drain_attachments(&api, ConfluenceContentType::Page, "PAGED")
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "att-1");
        assert_eq!(all[1].id, "att-2");
    }

    #[tokio::test]
    async fn run_download_leaf_page_adf() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.format = DownloadFormat::Adf;
        params.max_depth = 1;
        params.on_conflict = OnConflict::Skip;

        assert!(run_download(&api, &params).await.is_ok());
    }

    #[tokio::test]
    async fn run_download_resume_skip() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);

        // A manifest written on Unix records `/`, and one an earlier version
        // wrote on Windows `\`. Either resumes on every platform.
        for separator in ["/", "\\"] {
            let temp = tempfile::tempdir().unwrap();
            let at = |path: &str| temp.path().join(path);
            let manifest = serde_json::json!({
                "12345": {
                    "title": "Root Page",
                    "path": format!("12345-root-page{separator}index.md"),
                },
                "999": {
                    "title": "Other",
                    "path": format!("999-other{separator}index.md"),
                },
            });
            std::fs::write(at("manifest.json"), manifest.to_string()).unwrap();
            for page in ["12345-root-page", "999-other"] {
                std::fs::create_dir_all(at(page)).unwrap();
                std::fs::write(at(page).join("index.md"), "kept").unwrap();
                std::fs::write(at(page).join("meta.json"), "{}").unwrap();
            }

            let mut params = base_params(temp.path(), server.uri());
            params.resume = true;
            let found = run_download(&api, &params).await.unwrap().pages;

            assert_eq!(
                std::fs::read_to_string(at("12345-root-page/index.md")).unwrap(),
                "kept",
                "{separator}"
            );
            assert_eq!(found["12345"].path, "12345-root-page/index.md");
            let log = std::fs::read_to_string(at("download.log")).unwrap();
            assert!(
                log.contains("[skipped]  12345  12345-root-page/index.md  (resume)"),
                "{separator}: {log}"
            );
            assert!(!log.contains("[new-path]"), "{separator}: {log}");
            // The rewritten manifest records `/`, for this run's page and an
            // earlier run's alike.
            let written: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(at("manifest.json")).unwrap())
                    .unwrap();
            assert_eq!(written["12345"]["path"], "12345-root-page/index.md");
            assert_eq!(written["999"]["path"], "999-other/index.md");
        }
    }

    #[tokio::test]
    async fn run_download_resume_moved_path_downloads() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        // Pre-existing manifest has a different path for the same ID.
        let manifest = serde_json::json!({
            "12345": {"title": "Old Name", "path": "12345-old-name/index.md"}
        });
        std::fs::write(
            temp.path().join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let mut params = base_params(temp.path(), server.uri());
        params.resume = true;
        assert!(run_download(&api, &params).await.is_ok());

        assert!(temp.path().join("12345-root-page/index.md").exists());
        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        assert!(
            log.contains("[new-path]  12345  12345-root-page/index.md  (was: 12345-old-name/"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn run_download_resume_new_page_downloads() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        // Manifest exists but does not mention page "12345".
        let manifest = serde_json::json!({
            "999": {"title": "Other", "path": "999-other/index.md"}
        });
        std::fs::write(
            temp.path().join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let mut params = base_params(temp.path(), server.uri());
        params.resume = true;
        assert!(run_download(&api, &params).await.is_ok());

        assert!(temp.path().join("12345-root-page/index.md").exists());
    }

    /// A link at `manifest.json` could name any file the process may read,
    /// which was copied under `.backups/` as a file that is not a manifest
    /// (rust-works/jiraiya#518). It is refused before anything is requested,
    /// with or without a resume.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_download_refuses_a_linked_manifest() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "not a manifest, but private").unwrap();

        for (target, resume) in [
            (secret.clone(), false),
            (secret.clone(), true),
            // A link to nothing is refused too, not replaced.
            (outside.path().join("missing"), true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let link = temp.path().join("manifest.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let mut params = base_params(temp.path(), server.uri());
            params.resume = resume;

            let err = run_download(&api, &params).await.unwrap_err();

            assert!(
                format!("{err:#}").contains("symbolic links are not allowed"),
                "{err:#}"
            );
            assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The output directory may itself be a link, as the caller names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_download_resumes_into_a_linked_output_directory() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("real")).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(temp.path().join("real"), &link).unwrap();
        let mut params = base_params(&link, server.uri());
        run_download(&api, &params).await.unwrap();

        params.resume = true;
        run_download(&api, &params).await.unwrap();

        let log = std::fs::read_to_string(link.join("download.log")).unwrap();
        assert!(log.contains("(resume)"), "{log}");
    }

    /// A pipe at `manifest.json` is refused rather than waited on.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_download_refuses_a_manifest_that_is_not_a_file() {
        let server = wiremock::MockServer::start().await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(temp.path().join("manifest.json"))
            .status();
        assert!(made.unwrap().success());

        let err = run_download(&api, &base_params(temp.path(), server.uri()))
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("it is not a regular file"),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_download_root_page_fetch_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("99999".to_string());

        let err = run_download(&api, &params).await.unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_download_child_fetch_failure_bails() {
        let server = wiremock::MockServer::start().await;
        // Page "100" — seeds successfully.
        let page_json = serde_json::json!({
            "id": "100",
            "title": "Root",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 1},
            "body": {
                "atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                }
            }
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/100"))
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
        // Children of "100" returns a child whose get_content fails with 500.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "500", "title": "Broken"}]
                })),
            )
            .mount(&server)
            .await;
        // Child's get_content returns 500 — download_page fails.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/500"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("nope"))
            .mount(&server)
            .await;
        // Child's child listing returns empty so the loop terminates.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/500/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("100".to_string());

        let err = run_download(&api, &params).await.unwrap_err();
        assert!(err.to_string().contains("failed to download"));
    }

    // ── folders and incomplete downloads ───────────────────────────

    /// Mocks `{collection}/{id}/direct-children` as `(id, type, title)`.
    async fn mock_children(
        server: &wiremock::MockServer,
        collection: &str,
        id: &str,
        children: &[(&str, &str, &str)],
    ) {
        let results: Vec<_> = children
            .iter()
            .map(|(id, content_type, title)| {
                serde_json::json!({"id": id, "type": content_type, "title": title})
            })
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{collection}/{id}/direct-children"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": results})),
            )
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_download_includes_pages_inside_folders() {
        let server = wiremock::MockServer::start().await;
        mock_children(&server, "pages", "100", &[("200", "folder", "Docs")]).await;
        mock_children(&server, "folders", "200", &[("300", "whiteboard", "Board")]).await;
        mock_children(&server, "whiteboards", "300", &[("400", "page", "Deep")]).await;
        mock_leaf_page(&server, "100").await;
        mock_leaf_page(&server, "400").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("100".to_string());

        run_download(&api, &params).await.unwrap();

        let deep = "100-root-page/200-docs/300-board/400-deep";
        assert!(temp.path().join(deep).join("index.md").exists());
        // Only pages have content files and manifest entries.
        assert!(!temp.path().join("100-root-page/200-docs/index.md").exists());
        let manifest = load_manifest(temp.path()).unwrap();
        assert_eq!(manifest.keys().collect::<Vec<_>>(), ["100", "400"]);
        assert_eq!(manifest["400"].parent_id.as_deref(), Some("300"));
        // Separated by `/` on every platform.
        assert_eq!(manifest["400"].path, format!("{deep}/index.md"));
        let asked_for_folder_as_page = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/wiki/api/v2/pages/200");
        assert!(!asked_for_folder_as_page);
    }

    #[tokio::test]
    async fn run_download_stops_at_max_depth_inside_folders() {
        let server = wiremock::MockServer::start().await;
        mock_children(&server, "pages", "100", &[("200", "folder", "Docs")]).await;
        mock_leaf_page(&server, "100").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("100".to_string());
        params.max_depth = 1;

        run_download(&api, &params).await.unwrap();
    }

    #[tokio::test]
    async fn run_download_fails_when_children_cannot_be_listed() {
        let server = wiremock::MockServer::start().await;
        mock_children(
            &server,
            "pages",
            "100",
            &[("200", "folder", "Broken"), ("300", "page", "Fine")],
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/folders/200/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        mock_leaf_page(&server, "100").await;
        mock_leaf_page(&server, "300").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("100".to_string());

        let err = run_download(&api, &params).await.unwrap_err().to_string();

        assert!(
            err.contains("the children of 1 item(s) could not be listed"),
            "{err}"
        );
        assert!(err.contains("200 \"Broken\""), "{err}");
        // The rest of the tree was still downloaded and recorded.
        assert!(temp.path().join("100-root-page/300-fine/index.md").exists());
        assert_eq!(load_manifest(temp.path()).unwrap().len(), 2);
        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        assert!(log.contains("[children-failed]  200"), "{log}");
        assert!(log.contains("1 children not listed"), "{log}");
    }

    /// A title filter does not hide a failure to look below a filtered page.
    #[tokio::test]
    async fn run_download_fails_when_a_filtered_page_cannot_be_listed() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "100").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("100".to_string());
        params.title_filter = Some("nothing".to_string());

        let err = run_download(&api, &params).await.unwrap_err();

        assert!(err.to_string().contains("could not be listed"), "{err}");
    }

    #[tokio::test]
    async fn run_download_fails_when_an_attachment_cannot_be_fetched() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "att1", "title": "gone.png",
                        "downloadLink": "/download/attachments/12345/gone.png"
                    }]
                })),
            )
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;

        let err = run_download(&api, &params).await.unwrap_err();

        assert!(err.to_string().contains("1 attachment"), "{err}");
        assert!(temp.path().join("12345-root-page/index.md").exists());
    }

    #[tokio::test]
    async fn run_download_from_space_includes_root_folders() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "200", "type": "folder", "title": "Loose", "ancestors": []}]
                })),
            )
            .mount(&server)
            .await;
        mock_children(&server, "folders", "200", &[("300", "page", "Inside")]).await;
        mock_leaf_page(&server, "300").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = None;
        params.space = Some("ENG".to_string());

        run_download(&api, &params).await.unwrap();

        assert!(temp.path().join("200-loose/300-inside/index.md").exists());
    }

    #[tokio::test]
    async fn run_download_from_space() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_no_root_containers(&server).await;

        // resolve_space_id
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        // list_space_root_pages — two roots
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "100", "title": "Alpha"},
                        {"id": "200", "title": "Beta"}
                    ]
                })),
            )
            .mount(&server)
            .await;

        mock_leaf_page(&server, "100").await;
        mock_leaf_page(&server, "200").await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = None;
        params.space = Some("ENG".to_string());

        assert!(run_download(&api, &params).await.is_ok());
        // Directory slugs come from the titles returned by
        // list_space_root_pages (Alpha/Beta), not the get_content title.
        assert!(temp.path().join("100-alpha/index.md").exists());
        assert!(temp.path().join("200-beta/index.md").exists());
    }

    #[tokio::test]
    async fn run_download_empty_space_early_return() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_no_root_containers(&server).await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = None;
        params.space = Some("EMPTY".to_string());

        assert!(run_download(&api, &params).await.is_ok());
        // No manifest written because we return before writing.
        assert!(!temp.path().join("manifest.json").exists());
    }

    #[tokio::test]
    async fn run_download_title_filter_skips_non_matching() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_no_root_containers(&server).await;

        // space → one root called "Welcome" with a child called "Architecture".
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "100", "title": "Welcome"}]
                })),
            )
            .mount(&server)
            .await;

        // children("100") = [{id: "200", title: "Architecture"}]
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/100/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "200", "title": "Architecture"}]
                })),
            )
            .mount(&server)
            .await;

        // Mock the "Architecture" page so the download succeeds.
        let page_json = serde_json::json!({
            "id": "200",
            "title": "Architecture",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 1},
            "parentId": "100",
            "body": {
                "atlas_doc_format": {
                    "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                }
            }
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/200"))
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
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/200/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = None;
        params.space = Some("ENG".to_string());
        params.title_filter = Some("architecture".to_string());

        assert!(run_download(&api, &params).await.is_ok());

        // Filtered-out root wrote no index.md.
        assert!(!temp.path().join("100-welcome/index.md").exists());
        // Matching child was downloaded under the filtered-out parent's dir.
        assert!(temp
            .path()
            .join("100-welcome/200-architecture/index.md")
            .exists());
    }

    // ── resume, manifest and existing files ────────────────────────

    /// Mocks one attachment on page `id`, whose content is `body`.
    pub(super) async fn mock_one_attachment(server: &wiremock::MockServer, id: &str, body: &str) {
        mock_attachment_list(
            server,
            id,
            serde_json::json!({"results": [{
                "id": "att-1",
                "title": "a.txt",
                "downloadLink": "/download/attachments/a.txt"
            }]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/download/attachments/a.txt"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
            .mount(server)
            .await;
    }

    /// The paths requested since the server was started.
    async fn requested(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url.path().to_string())
            .collect()
    }

    fn times(requests: &[String], path: &str) -> usize {
        requests.iter().filter(|r| *r == path).count()
    }

    const PAGE_FILE: &str = "12345-root-page/index.md";
    const META: &str = "12345-root-page/meta.json";
    const ATTACHMENT: &str = "12345-root-page/attachments/a.txt";
    /// The root page's own read, which every run makes to seed the tree.
    const PAGE_PATH: &str = "/wiki/api/v2/pages/12345";
    const ATTACHMENT_PATH: &str = "/wiki/download/attachments/a.txt";

    #[tokio::test]
    async fn resume_restores_deleted_files_and_nothing_else() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        mock_one_attachment(&server, "12345", "DATA").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;
        run_download(&api, &params).await.unwrap();
        params.resume = true;

        // Everything is in place: only the seeding read of the page, and no
        // attachment is fetched.
        server.reset().await;
        mock_leaf_page(&server, "12345").await;
        mock_one_attachment(&server, "12345", "DATA").await;
        run_download(&api, &params).await.unwrap();
        let requests = requested(&server).await;
        assert_eq!(times(&requests, PAGE_PATH), 1, "{requests:?}");
        assert_eq!(times(&requests, ATTACHMENT_PATH), 0, "{requests:?}");

        // A deleted attachment is fetched again, without rewriting the page.
        std::fs::remove_file(at(ATTACHMENT)).unwrap();
        std::fs::write(at(PAGE_FILE), "local edit").unwrap();
        run_download(&api, &params).await.unwrap();
        assert_eq!(std::fs::read_to_string(at(ATTACHMENT)).unwrap(), "DATA");
        assert_eq!(
            std::fs::read_to_string(at(PAGE_FILE)).unwrap(),
            "local edit"
        );

        // So is a deleted page file, or metadata file.
        for deleted in [PAGE_FILE, META] {
            std::fs::remove_file(at(deleted)).unwrap();
            run_download(&api, &params).await.unwrap();
            assert!(at(deleted).is_file(), "{deleted}");
        }
        let log = std::fs::read_to_string(at("download.log")).unwrap();
        assert!(log.contains("[missing]  12345"), "{log}");
    }

    /// Titles and error text from the site make safe file names and log
    /// lines, and names that then collide are told apart
    /// (rust-works/jiraiya#587).
    #[tokio::test]
    async fn hostile_attachment_titles_make_safe_file_names_and_log_lines() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let attachment = |id: &str, title: &str| {
            serde_json::json!({
                "id": id,
                "title": title,
                "downloadLink": format!("/download/attachments/{id}")
            })
        };
        mock_attachment_list(
            &server,
            "12345",
            serde_json::json!({"results": [
                attachment("att-1", "a\u{1b}[2J.txt"),
                attachment("att-2", "a[2J\u{202e}.txt"),
                attachment("att-3", "two\nlines\u{7}.bin"),
                attachment("att-4", "gone\u{1b}.txt")
            ]}),
        )
        .await;
        for id in ["att-1", "att-2", "att-3"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/download/attachments/{id}"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(id))
                .mount(&server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/download/attachments/att-4"))
            .respond_with(
                wiremock::ResponseTemplate::new(404)
                    .set_body_string("no\u{1b}]0;title\u{7}\r\n[attachment]  forged"),
            )
            .mount(&server)
            .await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;

        run_download(&api, &params).await.unwrap_err();

        let attachments = temp.path().join("12345-root-page/attachments");
        let mut names: Vec<String> = std::fs::read_dir(&attachments)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a[2J-att-1.txt", "a[2J-att-2.txt", "two lines.bin"]);
        for (name, body) in names.iter().zip(["att-1", "att-2", "att-3"]) {
            let saved = std::fs::read_to_string(attachments.join(name)).unwrap();
            assert_eq!(saved, body, "{name}");
        }

        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        let hidden: Vec<char> = log
            .chars()
            .filter(|c| terminal::is_removed_from_block(*c))
            .collect();
        assert!(hidden.is_empty(), "{hidden:?} in {log:?}");
        assert!(
            log.lines()
                .all(|line| line.is_empty() || line.starts_with('[') || line.starts_with("===")),
            "{log:?}"
        );
        assert!(!log.contains("\n[attachment]  forged"), "{log:?}");
        assert!(log.contains("gone.txt"), "{log:?}");
        assert!(log.contains("forged"), "{log:?}");
    }

    // ── blog posts ─────────────────────────────────────────────────

    /// Mocks blog post 777, its space, and its one attachment, whose content
    /// is `DATA`.
    async fn mock_blog_post(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "777",
                    "title": "Release notes",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 2},
                    "body": {"atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"Shipped\"}]}]}"
                    }}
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
                "/wiki/api/v2/blogposts/777/attachments",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": "att-1",
                        "title": "a.txt",
                        "downloadLink": "/download/attachments/a.txt"
                    }]
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(ATTACHMENT_PATH))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("DATA"))
            .mount(server)
            .await;
    }

    /// Parameters downloading blog post 777 with its attachments.
    fn blog_params(output_dir: &Path, instance_url: String) -> DownloadParams {
        DownloadParams {
            id: Some("777".to_string()),
            blog: true,
            include_attachments: true,
            ..base_params(output_dir, instance_url)
        }
    }

    const BLOG_FILE: &str = "777-release-notes/index.md";
    const BLOG_ATTACHMENT: &str = "777-release-notes/attachments/a.txt";
    const BLOG_PATH: &str = "/wiki/api/v2/blogposts/777";
    const BLOG_ATTACHMENTS_PATH: &str = "/wiki/api/v2/blogposts/777/attachments";

    #[tokio::test]
    async fn run_download_of_a_blog_post_writes_it_and_its_attachments() {
        let server = wiremock::MockServer::start().await;
        mock_blog_post(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);

        let manifest = run_download(&api, &blog_params(temp.path(), server.uri()))
            .await
            .unwrap()
            .pages;

        let jfm = std::fs::read_to_string(at(BLOG_FILE)).unwrap();
        assert!(jfm.contains("content_type: blogpost"), "{jfm}");
        assert!(jfm.contains("Shipped"), "{jfm}");
        assert_eq!(
            std::fs::read_to_string(at(BLOG_ATTACHMENT)).unwrap(),
            "DATA"
        );
        let meta = std::fs::read_to_string(at("777-release-notes/meta.json")).unwrap();
        assert!(meta.contains("\"id\": \"777\""), "{meta}");
        // Separated by `/` on every platform.
        assert_eq!(manifest["777"].path, BLOG_FILE);
        assert_eq!(manifest["777"].parent_id, None);
        let requests = requested(&server).await;
        // The blog post is read to seed the run and again for its body.
        assert_eq!(times(&requests, BLOG_PATH), 2, "{requests:?}");
        assert_eq!(times(&requests, BLOG_ATTACHMENTS_PATH), 1, "{requests:?}");
        // A blog post has no children, and nothing is asked of the pages.
        assert!(
            requests
                .iter()
                .all(|r| !r.contains("/pages/") && !r.contains("children")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn resume_restores_a_deleted_attachment_of_a_blog_post() {
        let server = wiremock::MockServer::start().await;
        mock_blog_post(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        let mut params = blog_params(temp.path(), server.uri());
        run_download(&api, &params).await.unwrap();

        params.resume = true;
        std::fs::remove_file(at(BLOG_ATTACHMENT)).unwrap();
        std::fs::write(at(BLOG_FILE), "local edit").unwrap();
        server.reset().await;
        mock_blog_post(&server).await;
        run_download(&api, &params).await.unwrap();

        assert_eq!(
            std::fs::read_to_string(at(BLOG_ATTACHMENT)).unwrap(),
            "DATA"
        );
        assert_eq!(
            std::fs::read_to_string(at(BLOG_FILE)).unwrap(),
            "local edit"
        );
        let requests = requested(&server).await;
        assert_eq!(times(&requests, BLOG_PATH), 1, "{requests:?}");
        assert_eq!(times(&requests, BLOG_ATTACHMENTS_PATH), 1, "{requests:?}");
    }

    /// Both kinds of download task (a fresh download, and a resumed one that
    /// only restores a missing attachment) link the HTTP they send to the
    /// invocation that started them (rust-works/jiraiya#406).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn download_tasks_link_their_requests_to_the_invocation() {
        use crate::request_log::{test_sink, RequestLogContext, CTX};

        let server = wiremock::MockServer::start().await;
        mock_blog_post(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = blog_params(temp.path(), server.uri());
        let fresh = RequestLogContext::mcp("confluence_download");
        let fresh_id = fresh.invocation_id.clone();
        CTX.scope(fresh, run_download(&api, &params)).await.unwrap();

        params.resume = true;
        std::fs::remove_file(temp.path().join(BLOG_ATTACHMENT)).unwrap();
        let resumed = RequestLogContext::mcp("confluence_download");
        let resumed_id = resumed.invocation_id.clone();
        CTX.scope(resumed, run_download(&api, &params))
            .await
            .unwrap();

        let paths = |id: &str| -> Vec<String> {
            test_sink::records_for(id)
                .iter()
                .filter_map(|record| record.url.as_deref())
                .map(|url| url.trim_start_matches(&server.uri()).to_string())
                .collect()
        };
        let (fresh, resumed) = (paths(&fresh_id), paths(&resumed_id));
        // The download task fetches the body and the attachments.
        assert!(
            fresh.iter().any(|p| p.starts_with(BLOG_ATTACHMENTS_PATH)),
            "{fresh:?}"
        );
        assert!(fresh.iter().any(|p| p.ends_with("/a.txt")), "{fresh:?}");
        // The restore task fetches the list and the missing attachment.
        assert!(
            resumed.iter().any(|p| p.starts_with(BLOG_ATTACHMENTS_PATH)),
            "{resumed:?}"
        );
        assert!(resumed.iter().any(|p| p.ends_with("/a.txt")), "{resumed:?}");
        // Nothing the site received went unlinked.
        let mut received: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| request.url[url::Position::BeforePath..].to_string())
            .collect();
        let mut logged = [fresh, resumed].concat();
        received.sort();
        logged.sort();
        assert_eq!(logged, received);
    }

    #[tokio::test]
    async fn skip_on_conflict_downloads_the_missing_attachments_of_a_blog_post() {
        let server = wiremock::MockServer::start().await;
        mock_blog_post(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        let mut params = blog_params(temp.path(), server.uri());
        run_download(&api, &params).await.unwrap();

        params.on_conflict = OnConflict::Skip;
        std::fs::remove_file(at(BLOG_ATTACHMENT)).unwrap();
        run_download(&api, &params).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(at(BLOG_ATTACHMENT)).unwrap(),
            "DATA"
        );
    }

    #[tokio::test]
    async fn seed_roots_refuses_a_blog_post_with_a_space_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let api = build_api(&server);
        let err = seed_roots(&api, Some("777"), Some("ENG"), true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "A blog post is downloaded by its ID: a space cannot be given with a blog post"
        );
        let err = seed_roots(&api, None, None, true).await.unwrap_err();
        assert_eq!(err.to_string(), "a blog post ID must be provided");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn seed_roots_fails_for_a_blog_post_that_cannot_be_read() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(BLOG_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let api = build_api(&server);
        assert!(seed_roots(&api, Some("777"), None, true).await.is_err());
        let requests = requested(&server).await;
        assert_eq!(requests, [BLOG_PATH]);
    }

    #[test]
    fn body_type_names_the_content_with_a_body() {
        assert_eq!(body_type("page"), Some(ConfluenceContentType::Page));
        assert_eq!(body_type("blogpost"), Some(ConfluenceContentType::BlogPost));
        assert_eq!(body_type("folder"), None);
    }

    #[test]
    fn the_blog_flag_takes_an_id_and_not_a_space() {
        let cmd = DownloadCommand::try_parse_from(["download", "777", "--blog"]).unwrap();
        assert!(cmd.blog);
        assert!(DownloadCommand::try_parse_from(["download", "--space", "ENG", "--blog"]).is_err());
        assert!(DownloadCommand::try_parse_from(["download", "--blog"]).is_err());
    }

    #[tokio::test]
    async fn skip_on_conflict_restores_what_is_missing_beside_a_page() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        mock_one_attachment(&server, "12345", "DATA").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        std::fs::create_dir_all(at("12345-root-page")).unwrap();
        std::fs::write(at(PAGE_FILE), "mine").unwrap();

        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;
        params.on_conflict = OnConflict::Skip;
        run_download(&api, &params).await.unwrap();

        assert_eq!(std::fs::read_to_string(at(PAGE_FILE)).unwrap(), "mine");
        assert!(at(META).is_file());
        assert_eq!(std::fs::read_to_string(at(ATTACHMENT)).unwrap(), "DATA");
    }

    #[tokio::test]
    async fn existing_attachments_follow_on_conflict() {
        for (on_conflict, kept, backed_up) in [
            (OnConflict::Backup, "NEW", true),
            (OnConflict::Skip, "mine", false),
            (OnConflict::Overwrite, "NEW", false),
        ] {
            let server = wiremock::MockServer::start().await;
            mock_leaf_page(&server, "12345").await;
            mock_one_attachment(&server, "12345", "NEW").await;
            let api = build_arc_api(&server);
            let temp = tempfile::tempdir().unwrap();
            let at = |path: &str| temp.path().join(path);
            std::fs::create_dir_all(at("12345-root-page/attachments")).unwrap();
            std::fs::write(at(ATTACHMENT), "mine").unwrap();

            let mut params = base_params(temp.path(), server.uri());
            params.include_attachments = true;
            params.on_conflict = on_conflict.clone();
            run_download(&api, &params).await.unwrap();

            assert_eq!(
                std::fs::read_to_string(at(ATTACHMENT)).unwrap(),
                kept,
                "{on_conflict:?}"
            );
            let backup = std::fs::read_dir(at(".backups"))
                .ok()
                .map(|runs| {
                    runs.map(|run| run.unwrap().path().join(ATTACHMENT))
                        .map(|file| std::fs::read_to_string(file).unwrap())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert_eq!(backup == ["mine"], backed_up, "{on_conflict:?}: {backup:?}");
            // A skipped attachment is not even fetched.
            let fetched = times(&requested(&server).await, ATTACHMENT_PATH);
            assert_eq!(
                fetched,
                usize::from(!matches!(on_conflict, OnConflict::Skip))
            );
        }
    }

    #[tokio::test]
    async fn unchanged_attachments_are_not_backed_up() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        mock_one_attachment(&server, "12345", "DATA").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.include_attachments = true;
        params.on_conflict = OnConflict::Backup;
        run_download(&api, &params).await.unwrap();
        run_download(&api, &params).await.unwrap();

        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        assert!(!log.contains("[clobbered]  att-1"), "{log}");
    }

    #[tokio::test]
    async fn a_filtered_run_keeps_the_rest_of_the_manifest() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("999-other")).unwrap();
        std::fs::write(temp.path().join("999-other/index.md"), "earlier").unwrap();
        std::fs::write(
            temp.path().join("manifest.json"),
            serde_json::json!({
                "999": {"title": "Other", "path": "999-other/index.md"},
                "888": {"title": "Gone", "path": "888-gone/index.md"}
            })
            .to_string(),
        )
        .unwrap();

        for resume in [false, true] {
            let mut params = base_params(temp.path(), server.uri());
            params.title_filter = Some("matches nothing".to_string());
            params.resume = resume;
            let downloaded = run_download(&api, &params).await.unwrap().pages;

            assert!(downloaded.is_empty());
            // The entry whose file is gone is dropped.
            let manifest = load_manifest(temp.path()).unwrap();
            assert_eq!(manifest.keys().collect::<Vec<_>>(), ["999"]);
        }

        // A later run adds to it, and reports only its own pages.
        let downloaded = run_download(&api, &base_params(temp.path(), server.uri()))
            .await
            .unwrap()
            .pages;
        assert_eq!(downloaded.keys().collect::<Vec<_>>(), ["12345"]);
        assert_eq!(
            load_manifest(temp.path())
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["12345", "999"]
        );
        // The manifest was one of these, so it was not backed up.
        assert!(!temp.path().join(".backups").exists());
    }

    #[tokio::test]
    async fn another_programs_manifest_is_backed_up() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let theirs = r#"{"name": "web app", "icons": []}"#;
        std::fs::write(temp.path().join("manifest.json"), theirs).unwrap();

        run_download(&api, &base_params(temp.path(), server.uri()))
            .await
            .unwrap();

        let backups: Vec<_> = std::fs::read_dir(temp.path().join(".backups"))
            .unwrap()
            .map(|run| std::fs::read_to_string(run.unwrap().path().join("manifest.json")).unwrap())
            .collect();
        assert_eq!(backups, [theirs]);
        assert!(load_manifest(temp.path()).unwrap().contains_key("12345"));
    }

    #[tokio::test]
    async fn a_manifest_that_cannot_be_written_fails_the_run() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("manifest.json")).unwrap();

        let error = run_download(&api, &base_params(temp.path(), server.uri()))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("manifest"), "{error}");
    }

    // ── a folder as the root ───────────────────────────────────────

    #[tokio::test]
    async fn run_download_takes_a_folder_id() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "300").await;
        // `200` is no page, but a folder holding page `300`.
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/folders/200"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "200", "type": "folder", "title": "Docs", "status": "current",
                    "parentId": "100"
                })),
            )
            .mount(&server)
            .await;
        mock_children(&server, "folders", "200", &[("300", "page", "Root Page")]).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let mut params = base_params(temp.path(), server.uri());
        params.id = Some("200".to_string());

        let downloaded = run_download(&api, &params).await.unwrap().pages;

        assert!(temp
            .path()
            .join("200-docs/300-root-page/index.md")
            .is_file());
        assert_eq!(downloaded["300"].parent_id.as_deref(), Some("200"));
    }

    #[tokio::test]
    async fn run_download_of_an_unknown_id_reports_the_page_error() {
        let server = wiremock::MockServer::start().await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();

        let error = run_download(&api, &base_params(temp.path(), server.uri()))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("404"), "{error}");
        assert!(requested(&server)
            .await
            .contains(&"/wiki/api/v2/folders/12345".to_string()));
    }

    #[test]
    fn each_run_gets_its_own_backup_directory() {
        let temp = tempfile::tempdir().unwrap();
        let first = unused_backup_dir(temp.path(), "now");
        std::fs::create_dir(&first).unwrap();
        let second = unused_backup_dir(temp.path(), "now");
        std::fs::create_dir(&second).unwrap();
        assert_eq!(first, temp.path().join("now"));
        assert_eq!(second, temp.path().join("now-2"));
        assert_eq!(
            unused_backup_dir(temp.path(), "now"),
            temp.path().join("now-3")
        );
    }

    #[test]
    fn a_server_id_cannot_leave_the_output_directory() {
        assert_eq!(directory_name("../../x", "A/../B"), "______x-a-b");
    }

    #[tokio::test]
    async fn the_other_content_types_id_names_the_callers_flag() {
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            for flag in [DOWNLOAD_CLI, crate::atlassian::confluence_api::DOWNLOAD_MCP] {
                let server = wiremock::MockServer::start().await;
                crate::test_support::mount_read_as_the_other_type(&server, "777", asked).await;
                let api = build_arc_api(&server);
                let temp = tempfile::tempdir().unwrap();
                let params = DownloadParams {
                    id: Some("777".to_string()),
                    blog,
                    content_type_hint: flag,
                    ..base_params(temp.path(), server.uri())
                };
                let err = run_download(&api, &params).await.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    crate::test_support::other_type_hint("777", asked, flag)
                );
                // The content as asked for (for a page, then each other
                // container that could have the ID), then the other type.
                let requests = requested(&server).await;
                let (first, last) = if blog {
                    (BLOG_PATH, "/wiki/api/v2/pages/777")
                } else {
                    ("/wiki/api/v2/pages/777", BLOG_PATH)
                };
                assert_eq!(requests.first().map(String::as_str), Some(first));
                assert_eq!(requests.last().map(String::as_str), Some(last));
                assert!(!temp.path().join("manifest.json").exists());
            }
        }
    }

    /// With `blog`, any folder's ID. Without it, only a trashed or archived
    /// folder's: a current one is downloaded.
    #[tokio::test]
    async fn a_folder_the_download_cannot_take_is_named() {
        use crate::test_support::{assert_looked_up_as_folder, mount_read_as_folder};
        for blog in [false, true] {
            let server = wiremock::MockServer::start().await;
            if !blog {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path("/wiki/api/v2/folders/777"))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({
                            "id": "777", "title": "Old", "status": "trashed", "spaceId": "98"
                        }),
                    ))
                    // Read as a root to download, then again to name it.
                    .expect(2)
                    .mount(&server)
                    .await;
            }
            mount_read_as_folder(&server, "777").await;
            let api = build_arc_api(&server);
            let temp = tempfile::tempdir().unwrap();
            let params = DownloadParams {
                id: Some("777".to_string()),
                blog,
                ..base_params(temp.path(), server.uri())
            };
            let err = run_download(&api, &params).await.unwrap_err();
            let asked = ConfluenceContentType::from_blog_flag(blog).noun();
            assert_eq!(
                err.to_string(),
                format!(
                    "777 is a folder, not a {asked}: only a current folder is downloaded, and \
                     without `--blog`"
                )
            );
            // A page download reads a folder as its root before naming it.
            assert_looked_up_as_folder(&server, "777", if blog { 1 } else { 2 }).await;
            assert!(!temp.path().join("manifest.json").exists());
        }
    }

    // ── cancellation (rust-works/jiraiya#417) ──────────────────────

    /// How long the child page's body takes to arrive in the cancellation
    /// tests: long enough to cancel while it is in flight.
    const SLOW_BODY: std::time::Duration = std::time::Duration::from_millis(1000);

    /// A root page `100`, downloaded at once, with one child page `200`,
    /// whose body is slow.
    async fn mock_root_and_slow_child(server: &wiremock::MockServer) {
        mock_children(server, "pages", "100", &[("200", "page", "Child")]).await;
        mock_leaf_page(server, "100").await;
        mock_children(server, "pages", "200", &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/200"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "id": "200", "title": "Child", "status": "current",
                        "spaceId": "98765", "version": {"number": 1},
                        "body": {"atlas_doc_format":
                            {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
                    }))
                    .set_delay(SLOW_BODY),
            )
            .mount(server)
            .await;
    }

    /// Returns once the root page is written and the child's body has been
    /// asked for.
    async fn child_body_in_flight(server: &wiremock::MockServer, dir: &Path) {
        loop {
            let asked = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.url.path() == "/wiki/api/v2/pages/200");
            if asked && dir.join("100-root-page/meta.json").is_file() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Every file below `dir`, relative to it, with `/` separators.
    fn files_below(dir: &Path) -> Vec<String> {
        fn visit(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, out);
                } else {
                    let relative = path.strip_prefix(root).unwrap().to_string_lossy();
                    out.push(portable_path(&relative));
                }
            }
        }
        let mut out = Vec::new();
        visit(dir, dir, &mut out);
        out.sort();
        out
    }

    #[tokio::test]
    async fn a_cancelled_download_stops_its_requests_and_writes() {
        let server = wiremock::MockServer::start().await;
        mock_root_and_slow_child(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            id: Some("100".to_string()),
            ..base_params(temp.path(), server.uri())
        };
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(run_download_until(&api, &params, &cancel), async {
            child_body_in_flight(&server, temp.path()).await;
            cancel.cancel();
        });

        // It stops at once, rather than when the child's body arrives: only
        // the root page finished.
        let err = result.unwrap_err();
        let cancelled = err.downcast_ref::<DownloadCancelled>().unwrap();
        assert_eq!(cancelled.pages, 1);
        assert!(
            err.to_string()
                .starts_with("Download cancelled after 1 page(s); the rest were not downloaded."),
            "{err}"
        );

        // Nothing more is asked for or written once the call has returned.
        let asked = server.received_requests().await.unwrap().len();
        tokio::time::sleep(SLOW_BODY + std::time::Duration::from_millis(500)).await;
        assert_eq!(server.received_requests().await.unwrap().len(), asked);
        assert_eq!(
            files_below(temp.path()),
            [
                "100-root-page/index.md",
                "100-root-page/meta.json",
                "download.log",
                "manifest.json"
            ]
        );
        // The manifest lists the page that finished, and the log says the
        // run was cancelled.
        assert_eq!(
            load_manifest(temp.path())
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["100"]
        );
        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        assert!(log.contains("=== cancelled: 1 downloaded"), "{log}");
    }

    #[tokio::test]
    async fn a_download_cancelled_while_listing_children_stops_the_walk() {
        let server = wiremock::MockServer::start().await;
        // The root has two child pages. The first one's children are listed
        // slowly, while the second waits in the queue.
        mock_children(
            &server,
            "pages",
            "100",
            &[("200", "page", "Child"), ("300", "page", "Other")],
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/200/direct-children",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [
                        {"id": "400", "type": "page", "title": "Grandchild"}
                    ]}))
                    .set_delay(SLOW_BODY),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        for id in ["100", "200", "300"] {
            mock_leaf_page(&server, id).await;
        }
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            id: Some("100".to_string()),
            ..base_params(temp.path(), server.uri())
        };
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(run_download_until(&api, &params, &cancel), async {
            loop {
                let listed = server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|r| r.url.path() == "/wiki/api/v2/pages/200/direct-children");
                if listed {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            cancel.cancel();
        });

        // The walk stopped: the second child, still queued, and the
        // grandchild, never listed, were never asked for.
        let err = result.unwrap_err();
        assert!(err.downcast_ref::<DownloadCancelled>().is_some(), "{err}");
        let asked = server.received_requests().await.unwrap().len();
        tokio::time::sleep(SLOW_BODY + std::time::Duration::from_millis(500)).await;
        let requests = requested(&server).await;
        assert_eq!(requests.len(), asked);
        assert!(
            !requests
                .iter()
                .any(|r| r.contains("/300") || r.contains("/400")),
            "{requests:?}"
        );
        let log = std::fs::read_to_string(temp.path().join("download.log")).unwrap();
        assert!(log.contains("=== cancelled: "), "{log}");
    }

    #[tokio::test]
    async fn a_download_cancelled_during_attachments_lists_the_page() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        mock_attachment_list(
            &server,
            "12345",
            serde_json::json!({"results": [{
                "id": "att-1", "title": "a.txt", "downloadLink": "/download/attachments/a.txt"
            }]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/download/attachments/a.txt"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string("text")
                    .set_delay(SLOW_BODY),
            )
            .mount(&server)
            .await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            include_attachments: true,
            ..base_params(temp.path(), server.uri())
        };
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(run_download_until(&api, &params, &cancel), async {
            while times(
                &requested(&server).await,
                "/wiki/download/attachments/a.txt",
            ) == 0
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            cancel.cancel();
        });

        // The page is on disk, so the manifest lists it; the attachment is
        // not.
        let err = result.unwrap_err();
        assert_eq!(err.downcast_ref::<DownloadCancelled>().unwrap().pages, 1);
        assert_eq!(
            load_manifest(temp.path())
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["12345"]
        );
        tokio::time::sleep(SLOW_BODY + std::time::Duration::from_millis(500)).await;
        assert!(temp.path().join(PAGE_FILE).is_file());
        assert!(!temp.path().join(ATTACHMENT).exists());
    }

    #[test]
    fn a_cancelled_download_says_when_its_manifest_could_not_be_written() {
        let cancelled = DownloadCancelled {
            pages: 2,
            output_dir: PathBuf::from("out"),
            manifest_error: Some("disk full".to_string()),
            moved: Some("Old files were moved.".to_string()),
        };
        let manifest = PathBuf::from("out").join(MANIFEST_FILE);
        assert_eq!(
            cancelled.to_string(),
            format!(
                "Download cancelled after 2 page(s); the rest were not downloaded. {} could \
                 not be written to list them: disk full. Old files were moved.",
                manifest.display()
            )
        );
    }

    #[tokio::test]
    async fn dropping_a_download_aborts_its_tasks() {
        let server = wiremock::MockServer::start().await;
        mock_root_and_slow_child(&server).await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let params = DownloadParams {
            id: Some("100".to_string()),
            ..base_params(temp.path(), server.uri())
        };
        tokio::select! {
            result = run_download(&api, &params) => panic!("finished first: {result:?}"),
            () = child_body_in_flight(&server, temp.path()) => {}
        }

        // The child's task went with the dropped call: it neither asks for
        // anything more nor writes the child's files (rust-works/jiraiya#412).
        let asked = server.received_requests().await.unwrap().len();
        tokio::time::sleep(SLOW_BODY + std::time::Duration::from_millis(500)).await;
        assert_eq!(server.received_requests().await.unwrap().len(), asked);
        assert_eq!(
            files_below(temp.path()),
            ["100-root-page/index.md", "100-root-page/meta.json"]
        );
    }

    #[tokio::test]
    async fn a_download_cancelled_before_it_starts_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        let api = build_arc_api(&server);
        let temp = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = run_download_until(&api, &base_params(temp.path(), server.uri()), &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Download cancelled before any page was downloaded"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(files_below(temp.path()).is_empty());
    }

    // ── Failed files (rust-works/jiraiya#561) ──────────────────────

    /// Runs [`download_page`] of page `id` into `dir`, keeping its backups in
    /// `backup_dir`, and says whether it succeeded and how many failed.
    async fn fetch_page(
        server: &wiremock::MockServer,
        id: &str,
        dir: &Path,
        on_conflict: OnConflict,
        backup_dir: &Path,
    ) -> (bool, usize) {
        let config = DownloadConfig {
            format: DownloadFormat::Jfm,
            ext: "md".to_string(),
            instance_url: server.uri(),
            on_conflict,
            output_dir: dir.to_path_buf(),
            backup_dir: backup_dir.to_path_buf(),
            include_attachments: false,
            read_jira: true,
            contents: false,
            export: OnceLock::new(),
        };
        let stats = DownloadStats::new();
        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());
        let downloaded = download_page(
            &build_api(server),
            ConfluenceContentType::Page,
            id,
            "A\u{1b}[2J title",
            dir,
            &None,
            &config,
            &stats,
            &log,
            "index.md",
        )
        .await;
        (
            downloaded == PageOutcome::Present,
            stats.failed.load(Ordering::Relaxed),
        )
    }

    #[tokio::test]
    async fn download_page_counts_a_file_it_cannot_write() {
        let server = wiremock::MockServer::start().await;
        mock_leaf_page(&server, "12345").await;
        let temp = tempfile::tempdir().unwrap();
        let backups = temp.path().join(".backups");

        // A directory is where the page's file, and then its meta.json, go.
        for taken in ["index.md", META_FILE] {
            let dir = temp.path().join(format!("taken-{taken}"));
            std::fs::create_dir_all(dir.join(taken)).unwrap();
            let outcome = fetch_page(&server, "12345", &dir, OnConflict::Overwrite, &backups).await;
            assert_eq!(outcome, (false, 1), "{taken}");
        }

        // A file is where the page's directory goes.
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let outcome = fetch_page(
            &server,
            "12345",
            &file.join("page"),
            OnConflict::Overwrite,
            &backups,
        )
        .await;
        assert_eq!(outcome, (false, 1));

        // A file is where the backups go.
        let dir = temp.path().join("kept");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.md"), "old").unwrap();
        let outcome = fetch_page(&server, "12345", &dir, OnConflict::Backup, &file).await;
        assert_eq!(outcome, (false, 1));
        assert_eq!(
            std::fs::read_to_string(dir.join("index.md")).unwrap(),
            "old"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_page_counts_a_missing_meta_file_it_cannot_write() {
        use std::os::unix::fs::PermissionsExt;

        let server = wiremock::MockServer::start().await;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("index.md"), "old").unwrap();
        let allow = |mode: u32| {
            std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };

        allow(0o500);
        let backups = temp.path().join(".backups");
        let outcome = fetch_page(&server, "12345", temp.path(), OnConflict::Skip, &backups).await;
        allow(0o700);

        // Root writes in spite of the permissions.
        if !temp.path().join(META_FILE).exists() {
            assert_eq!(outcome, (false, 1));
        }
    }

    #[tokio::test]
    async fn download_page_counts_a_body_it_cannot_convert() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Odd",
                    "status": "current",
                    "spaceId": "98765",
                    "version": {"number": 1},
                    "body": {"atlas_doc_format": {"value": "{\"not\":\"a document\"}"}}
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
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("page");

        let backups = temp.path().join(".backups");
        let outcome = fetch_page(&server, "12345", &dir, OnConflict::Overwrite, &backups).await;

        assert_eq!(outcome, (false, 1));
        assert!(!dir.join("index.md").exists());
    }

    #[tokio::test]
    async fn download_page_attachments_counts_a_backup_it_cannot_make() {
        let server = wiremock::MockServer::start().await;
        mock_attachment_list(
            &server,
            "PG",
            serde_json::json!({"results": [{
                "id": "att-1",
                "title": "kept",
                "downloadLink": "/download/attachments/PG/kept"
            }]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/download/attachments/PG/kept",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"NEW".to_vec()))
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let kept = temp.path().join("attachments").join("kept");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "OLD").unwrap();
        // A file is where the backups go.
        let backup_dir = temp.path().join("file");
        std::fs::write(&backup_dir, "x").unwrap();
        let config = DownloadConfig {
            format: DownloadFormat::Jfm,
            ext: "md".to_string(),
            instance_url: String::new(),
            on_conflict: OnConflict::Backup,
            output_dir: temp.path().to_path_buf(),
            backup_dir,
            include_attachments: true,
            read_jira: true,
            contents: false,
            export: OnceLock::new(),
        };
        let log: Mutex<Vec<LogEntry>> = Mutex::new(Vec::new());

        let failures = download_page_attachments(
            &build_api(&server),
            ConfluenceContentType::Page,
            "PG",
            "Page",
            temp.path(),
            &config,
            &config.on_conflict,
            &log,
        )
        .await;

        assert_eq!(failures.failures, 1);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "OLD");
    }
}
