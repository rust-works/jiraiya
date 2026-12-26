//! Publishing a local folder of JFM/Markdown files as a Confluence Cloud page
//! tree (`jiraiya confluence push` and the `confluence_push` MCP tool).
//!
//! `confluence push` is the counterpart to `confluence download`: it walks a
//! local directory of `.md` files in deterministic parent-before-child order,
//! maps directory structure (`index.md`, sibling `.md` files, and nested
//! `<sub/>/index.md` or `<sub/>.md` pairs) onto a Confluence page hierarchy,
//! uploads local images, on a line of their own or among text, as attachments on their owning page,
//! rewrites relative `.md` links between pages in the tree to their Confluence
//! URLs, and records page IDs, versions and attachment SHA-256 digests in
//! `manifest.json` using `/`-separated portable paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use crate::atlassian::adf_compare::{held_digest, same_body};
use crate::atlassian::adf_patch::jfm_diff;
use crate::atlassian::adf_schema::drift::hex_encode;
use crate::atlassian::adf_validated::{fill_missing_local_ids, ValidatedAdfDocument};
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata, UpdateOutcome};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::attrs::Attrs;
use crate::atlassian::confluence_api::{
    title_taken, ConfluenceApi, ContentTypeHint, WRITE_CLI, WRITE_MCP,
};
use crate::atlassian::confluence_links::{body_warnings, check_attributes, LinkWrite};
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_types::{
    check_page_title, ConfluenceAttachment, ConfluenceContentType, NewContentOptions, PageStatus,
    HISTORICAL_STATUS,
};
use crate::atlassian::confluence_write::{
    check_frontmatter_keys, check_version_message, draft_message_warning, listed_comment_markers,
    same_site,
};
use crate::atlassian::convert::{is_file_image, markdown_to_adf, read_image};
use crate::atlassian::create::{Creates, DocumentSite};
use crate::atlassian::document::{split_frontmatter, strip_bom, ConfluenceFrontmatter};
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};
use crate::atlassian::inline_comment::{
    annotation_ids, check_write_anchors_after, keep_added_highlights, OnDetach,
};
use crate::atlassian::interrupt::{self, Cancelled};
use crate::atlassian::media_embed::{
    classify_target, find_image_refs, media_attr_block, percent_decode, read_image_file,
    resolve_image_file, ImageDir, ImageTarget, MediaRef,
};
use crate::atlassian::warnings;
use crate::utils::checked_file::{read_resolved_to_string, CheckedFile};
use crate::utils::download::replace_file;
use crate::utils::path::display_path;

/// File name of the push/download manifest in the root directory.
pub const MANIFEST_FILE: &str = "manifest.json";

/// Placeholder `fileId` used when validating a body before an attachment has
/// been uploaded (for example during `--dry-run`).
const PREVIEW_FILE_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Directory names skipped during `.md` page discovery (attachment binaries
/// saved by `confluence download` live under `attachments/`).
const ATTACHMENTS_DIR_NAME: &str = "attachments";

/// Metadata files created by `confluence download` or `confluence push` that
/// are never treated as content files.
const IGNORED_FILES: [&str; 3] = [MANIFEST_FILE, "meta.json", "download.log"];

/// Surface-specific override hints for refusal messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushHints {
    /// How to bypass a stale-version check.
    pub ignore_version: &'static str,
    /// How to allow detaching open inline comments.
    pub detach_comments: &'static str,
    /// How to allow overwriting unpublished editor drafts.
    pub overwrite_editor_draft: &'static str,
    /// How to allow unknown or cross-page stored media.
    pub unlink_media: &'static str,
    /// Content-type hint for wrong-type remote IDs.
    pub content_type: ContentTypeHint,
}

/// CLI hints for [`PushOptions`].
pub const PUSH_CLI: PushHints = PushHints {
    ignore_version: "pass --ignore-version",
    detach_comments: "pass --detach-comments",
    overwrite_editor_draft: "pass --overwrite-editor-draft",
    unlink_media: "pass --unlink-media",
    content_type: WRITE_CLI,
};

/// MCP hints for [`PushOptions`].
pub const PUSH_MCP: PushHints = PushHints {
    ignore_version: "set `ignore_version: true`",
    detach_comments: "set `detach_comments: true`",
    overwrite_editor_draft: "set `overwrite_editor_draft: true`",
    unlink_media: "set `unlink_media: true`",
    content_type: WRITE_MCP,
};

/// Attachment record stored per page in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAttachment {
    /// Confluence attachment ID (e.g. `att12345`).
    pub id: String,
    /// Underlying media `fileId` used in ADF `media` nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// `sha256:<hex>` of the local file when last uploaded.
    pub sha256: String,
}

/// Per-page record in `manifest.json`, backward-compatible with
/// `confluence download`'s `ManifestEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushManifestEntry {
    /// Page title at last sync.
    pub title: String,
    /// `/`-separated path relative to the root directory.
    pub path: String,
    /// Confluence parent page or folder ID, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Preserves `confluence download`'s `root` metadata verbatim when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Value>,
    /// Space key of the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Confluence page version number after last sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Uploaded attachments keyed by lowercase filename.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attachments: BTreeMap<String, ManifestAttachment>,
}

/// Options controlling `plan_push` and `apply_push`.
#[derive(Debug, Clone)]
pub struct PushOptions {
    /// Root local directory containing `.md` files.
    pub input_dir: PathBuf,
    /// Explicit target Confluence space key (overrides frontmatter/manifest).
    pub space_key: Option<String>,
    /// Explicit parent page or folder ID for top-level pages in `input_dir`.
    pub parent_id: Option<String>,
    /// Optional prefix prepended to every resolved page title.
    pub title_prefix: Option<String>,
    /// Optional version message stored on updated pages.
    pub version_message: Option<String>,
    /// Overwrite remote pages whose version moved past the recorded version.
    pub ignore_version: bool,
    /// Allow updates that drop open inline-comment highlights.
    pub detach_comments: bool,
    /// Allow updates that overwrite unpublished Confluence editor drafts.
    pub overwrite_editor_draft: bool,
    /// Allow bodies with `UNKNOWN_MEDIA_ID` or cross-page stored file media.
    pub unlink_media: bool,
    /// Surface-specific hints used in refusal messages.
    pub hints: PushHints,
}

impl PushOptions {
    fn on_detach(&self) -> OnDetach {
        if self.detach_comments {
            OnDetach::Allow
        } else {
            OnDetach::Refuse(Some(self.hints.detach_comments))
        }
    }

    fn on_editor_draft(&self) -> OnEditorDraft {
        if self.overwrite_editor_draft {
            OnEditorDraft::Overwrite
        } else {
            OnEditorDraft::Refuse(Some(self.hints.overwrite_editor_draft))
        }
    }

    fn on_unknown_media(&self) -> OnUnknownMedia {
        if self.unlink_media {
            OnUnknownMedia::Unlink
        } else {
            OnUnknownMedia::Refuse(Some(self.hints.unlink_media))
        }
    }
}

/// How a planned page's parent is determined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlannedParent {
    /// Space top level (no explicit parent).
    SpaceTop,
    /// Existing Confluence page or folder ID.
    Existing {
        /// Confluence page or folder ID.
        id: String,
    },
    /// Another page in this push that has not been created yet.
    NewPage {
        /// `/`-separated relative path of the parent `.md` file.
        path: String,
    },
}

/// Planned operation for a single page in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlannedPageAction {
    /// Create a brand-new Confluence page.
    Create {
        /// Attachment filenames that will be uploaded to the new page.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments_to_upload: Vec<String>,
    },
    /// Update an existing Confluence page.
    Update {
        /// Existing Confluence page ID.
        page_id: String,
        /// Current version on Confluence before the update.
        #[serde(skip_serializing_if = "Option::is_none")]
        base_version: Option<u32>,
        /// Previous title when the update renames the page.
        #[serde(skip_serializing_if = "Option::is_none")]
        title_from: Option<String>,
        /// Whether the body (or its attachments/links) changes.
        body_changed: bool,
        /// Unified JFM diff when the body changes.
        #[serde(skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        /// New attachment filenames to upload.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments_to_upload: Vec<String>,
        /// Existing attachment filenames whose binary changed and will gain a new version.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments_to_update: Vec<String>,
    },
    /// Existing Confluence page already matches title, body and attachments.
    Unchanged {
        /// Existing Confluence page ID.
        page_id: String,
        /// Current Confluence page version.
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<u32>,
    },
}

/// Public summary of one page in a [`PushPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedPage {
    /// `/`-separated path relative to `input_dir`.
    pub path: String,
    /// Resolved Confluence page title.
    pub title: String,
    /// Page status (`current` or `draft`).
    pub status: String,
    /// Resolved parent relationship.
    pub parent: PlannedParent,
    /// Planned action (`create`, `update`, or `unchanged`).
    #[serde(flatten)]
    pub action: PlannedPageAction,
}

/// Aggregate counts for a push plan or completed push.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PushCounts {
    /// Total `.md` pages discovered in the folder.
    pub total: usize,
    /// Pages to create (or created).
    pub created: usize,
    /// Existing pages to update (or updated).
    pub updated: usize,
    /// Existing pages skipped as unchanged.
    pub unchanged: usize,
    /// New attachments to upload (or uploaded).
    pub attachments_uploaded: usize,
    /// Existing attachments to update with a new version (or updated).
    pub attachments_updated: usize,
}

/// Complete validated plan for pushing a local Markdown folder.
#[derive(Debug)]
pub struct PushPlan {
    /// Canonical or caller-supplied root directory.
    pub input_dir: PathBuf,
    /// Path to `manifest.json` inside `input_dir`.
    pub manifest_path: PathBuf,
    /// Target Confluence space key.
    pub space_key: String,
    /// Target Confluence space ID (`None` only on an offline dry run).
    pub space_id: Option<String>,
    /// Warnings collected during planning (without a `warning: ` prefix).
    pub warnings: Vec<String>,
    /// Planned pages in deterministic parent-before-child order.
    pub pages: Vec<PlannedPage>,
    /// Aggregate counts across `pages`.
    pub counts: PushCounts,
    /// Internal execution data used by [`apply_push`].
    internal: Vec<InternalPage>,
    /// Loaded `manifest.json` prior to mutations.
    loaded_manifest: BTreeMap<String, PushManifestEntry>,
    /// `input_dir` as resolved when the plan was made.
    canonical_root: PathBuf,
    /// Options the plan was built with.
    options: PushOptions,
}

impl PushPlan {
    /// Whether applying this plan would create or update at least one page.
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.counts.created > 0 || self.counts.updated > 0
    }
}

/// Outcome of a single page after [`apply_push`] completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedPage {
    /// `/`-separated path relative to `input_dir`.
    pub path: String,
    /// Confluence page ID.
    pub page_id: String,
    /// Confluence page title.
    pub title: String,
    /// Outcome: `"created"`, `"updated"`, or `"unchanged"`.
    pub outcome: &'static str,
    /// Resulting Confluence page version, only when Confluence named it: in
    /// the answer to the write, or, for a page this push did not write, when
    /// it was read. Left out for an updated draft, which stays at version 1,
    /// and when the answer did not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Attachment filenames uploaded as new attachments on this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments_uploaded: Vec<String>,
    /// Attachment filenames updated to a new binary version on this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments_updated: Vec<String>,
}

/// Report returned by [`apply_push`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushReport {
    /// Target Confluence space key.
    pub space_key: String,
    /// Target Confluence space ID.
    pub space_id: String,
    /// Root local directory pushed.
    pub input_dir: String,
    /// Path to the written `manifest.json`.
    pub manifest_path: String,
    /// Aggregate counts.
    pub counts: PushCounts,
    /// IDs of newly created pages, in creation order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub created_ids: Vec<String>,
    /// IDs of updated existing pages, in tree order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub updated_ids: Vec<String>,
    /// Per-page results in tree order.
    pub pages: Vec<AppliedPage>,
    /// Warnings collected during planning and execution.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// ── Internal structures ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct LocalImage {
    /// Filename used on Confluence (basename of `local_path`).
    filename: String,
    /// Lowercase key for case-insensitive matching.
    key_lower: String,
    /// Verified path on disk inside `input_dir`.
    local_path: PathBuf,
    /// `sha256:<hex>` of the local file.
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ImagePlan {
    Unchanged {
        attachment_id: String,
        file_id: String,
    },
    Upload,
    Update {
        attachment_id: String,
    },
}

#[derive(Debug, Clone)]
struct PlannedImage {
    image: LocalImage,
    plan: ImagePlan,
}

#[derive(Debug, Clone)]
struct InternalLink {
    /// Raw `href` string as parsed in the `link` mark.
    raw_href: String,
    /// Index in `internal` of the target `.md` page.
    target_idx: usize,
    /// Optional `#fragment` (without leading `#`).
    fragment: Option<String>,
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    abs_path: PathBuf,
    /// Where the walk found `abs_path` to be. The file is read from there.
    resolved_path: PathBuf,
    rel_path: String,
    parent_idx: Option<usize>,
}

#[derive(Debug, Clone)]
struct ParsedPage {
    discovered: DiscoveredFile,
    frontmatter: ConfluenceFrontmatter,
    title: String,
    status: PageStatus,
    raw_adf: AdfDocument,
    source_body: String,
    local_images: Vec<LocalImage>,
    /// Map from raw `url` written in Markdown `media` attrs -> lowercase filename key.
    image_url_to_key: BTreeMap<String, String>,
    /// Map from the placeholder `id` of each image among text, which the
    /// conversion read as a `mediaInline`, -> lowercase filename key.
    inline_images: BTreeMap<String, String>,
    md_links: Vec<InternalLink>,
    site: DocumentSite,
}

#[derive(Debug, Clone)]
struct InternalPage {
    parsed: ParsedPage,
    existing_id: Option<String>,
    explicit_parent_id: Option<String>,
    base_version: Option<u32>,
    title_changed: bool,
    body_changed: bool,
    stored_body: Option<Value>,
    /// The marks the plan put back on the body.
    kept_markers: Vec<String>,
    /// The file's `comment_markers`, when it was read from this page.
    listed_comment_markers: Option<Vec<String>>,
    images: Vec<PlannedImage>,
}

// ── Portable paths & manifest I/O ───────────────────────────────────────────

/// Converts a relative path string to `/`-separated portable form.
#[must_use]
pub fn portable_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Reads `manifest.json` from `input_dir`, returning an empty map when no
/// manifest exists yet. Fails when `manifest.json` is a symbolic link, cannot
/// be read or parsed, or maps two page IDs to the same path.
pub fn read_manifest(input_dir: &Path) -> Result<BTreeMap<String, PushManifestEntry>> {
    match std::fs::canonicalize(input_dir) {
        Ok(canonical_root) => read_manifest_in(input_dir, &canonical_root),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err).with_context(|| format!("Failed to resolve {}", input_dir.display())),
    }
}

/// The resolved path of the `manifest.json` in `dir`, to be read with
/// [`read_resolved_to_string`], or `None` when there is none, or no `dir`.
///
/// `dir` itself may be reached through links, as the caller names it.
///
/// # Errors
///
/// When `manifest.json` is a symbolic link or is not a regular file, and when
/// either cannot be looked at.
pub(crate) fn locate_manifest(dir: &Path) -> Result<Option<PathBuf>> {
    match std::fs::canonicalize(dir) {
        Ok(canonical_root) => locate_manifest_in(dir, &canonical_root),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Failed to resolve {}", dir.display())),
    }
}

/// [`locate_manifest`] of `input_dir`, which was resolved to `canonical_root`:
/// what is found is the `manifest.json` in that directory, or nothing.
fn locate_manifest_in(input_dir: &Path, canonical_root: &Path) -> Result<Option<PathBuf>> {
    let path = input_dir.join(MANIFEST_FILE);
    let in_root = canonical_root.join(MANIFEST_FILE);
    let meta = match std::fs::symlink_metadata(&in_root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect {}", path.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!(
            "Refusing to read {}: symbolic links are not allowed",
            path.display()
        );
    }
    if !meta.is_file() {
        bail!(
            "Refusing to read {}: it is not a regular file",
            path.display()
        );
    }
    // The name as the file system spells it, which may differ in case.
    let resolved = std::fs::canonicalize(&in_root)
        .with_context(|| format!("Failed to resolve {}", path.display()))?;
    // A link put there, or in place of the directory, since either was looked
    // at leads somewhere else.
    if resolved.parent() != Some(canonical_root)
        || !resolved
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(MANIFEST_FILE))
    {
        bail!(
            "Refusing to read {}: it changed after it was checked, and no longer is in {}",
            path.display(),
            display_path(canonical_root)
        );
    }
    Ok(Some(resolved))
}

/// [`read_manifest`] of `input_dir`, which was resolved to `canonical_root`.
fn read_manifest_in(
    input_dir: &Path,
    canonical_root: &Path,
) -> Result<BTreeMap<String, PushManifestEntry>> {
    let path = input_dir.join(MANIFEST_FILE);
    let Some(resolved) = locate_manifest_in(input_dir, canonical_root)? else {
        return Ok(BTreeMap::new());
    };
    let text = read_resolved_to_string(&resolved)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let mut manifest: BTreeMap<String, PushManifestEntry> = serde_json::from_str(&text)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    let mut seen_paths: BTreeMap<String, String> = BTreeMap::new();
    for (id, entry) in &mut manifest {
        entry.path = portable_path(&entry.path);
        let normalised: BTreeMap<String, ManifestAttachment> =
            std::mem::take(&mut entry.attachments)
                .into_iter()
                .map(|(k, v)| (k.to_lowercase(), v))
                .collect();
        entry.attachments = normalised;
        if let Some(other_id) = seen_paths.insert(entry.path.clone(), id.clone()) {
            bail!(
                "{} maps both page {other_id} and page {id} to {:?}",
                path.display(),
                entry.path
            );
        }
    }
    Ok(manifest)
}

/// Writes `manifest.json` atomically inside `input_dir`.
pub fn write_manifest(
    input_dir: &Path,
    manifest: &BTreeMap<String, PushManifestEntry>,
) -> Result<()> {
    let path = input_dir.join(MANIFEST_FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            bail!(
                "Refusing to overwrite {}: symbolic links are not allowed",
                display_path(&path)
            );
        }
    }
    let json = serde_json::to_string_pretty(manifest).context("Failed to serialize manifest")?;
    replace_file(&path, json.as_bytes())
        .with_context(|| format!("Failed to write {}", display_path(&path)))
}

/// Writes the manifest of a push into the directory that was pushed, resolved
/// to `canonical_root`, and fails if that path now leads anywhere else.
///
/// The requests since planning give time to put a link where the directory, or
/// one above it, was. One put there between this check and the write is still
/// followed.
fn write_pushed_manifest(
    canonical_root: &Path,
    manifest: &BTreeMap<String, PushManifestEntry>,
) -> Result<()> {
    if !std::fs::canonicalize(canonical_root).is_ok_and(|now| now == canonical_root) {
        bail!(
            "Refusing to write {MANIFEST_FILE}: the pushed directory is no longer {}",
            display_path(canonical_root)
        );
    }
    write_manifest(canonical_root, manifest)
}

// ── Tree discovery ──────────────────────────────────────────────────────────

/// Checks whether `dir` (or any non-ignored descendant directory) contains at
/// least one `.md` file, refusing any symbolic links encountered on the way.
fn dir_contains_markdown(dir: &Path) -> Result<bool> {
    let mut entries = sorted_dir_entries(dir)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path, file_type) in entries {
        if is_ignored_entry(&name, file_type.is_dir()) {
            continue;
        }
        if file_type.is_symlink() {
            bail!(
                "Refusing to follow symbolic link {} inside the pushed directory",
                path.display()
            );
        }
        if file_type.is_file() && has_md_extension(&name) {
            return Ok(true);
        }
        if file_type.is_dir() && dir_contains_markdown(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<(String, PathBuf, std::fs::FileType)>> {
    let read_dir = std::fs::read_dir(dir)
        .with_context(|| format!("Failed to read directory {}", dir.display()))?;
    let mut out = Vec::new();
    for entry in read_dir {
        let entry = entry.with_context(|| format!("Failed to read entry in {}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("Failed to inspect {}", path.display()))?;
        let file_type = meta.file_type();
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            if file_type.is_symlink() {
                bail!(
                    "Refusing to follow symbolic link {} inside the pushed directory",
                    path.display()
                );
            }
            continue;
        };
        out.push((name.to_string(), path, file_type));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn is_ignored_entry(name: &str, is_dir: bool) -> bool {
    if name.starts_with('.') {
        return true;
    }
    if is_dir {
        return name.eq_ignore_ascii_case(ATTACHMENTS_DIR_NAME);
    }
    IGNORED_FILES
        .iter()
        .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

fn has_md_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

fn is_index_md(name: &str) -> bool {
    name.eq_ignore_ascii_case("index.md")
}

fn relative_portable(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            bail!("Invalid relative path {}", rel.display());
        };
        let seg = seg
            .to_str()
            .with_context(|| format!("Non-UTF-8 path {}", path.display()))?;
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Where `path`, found under `root`, is, refusing anywhere outside
/// `canonical_root`.
fn resolve_inside(path: &Path, root: &Path, canonical_root: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve {}", path.display()))?;
    if !canonical.starts_with(canonical_root) {
        bail!(
            "Refusing path {} because it resolves outside {}",
            path.display(),
            root.display()
        );
    }
    Ok(canonical)
}

/// Discovers `.md` files under `input_dir` in deterministic parent-before-child
/// preorder.
fn discover_tree(input_dir: &Path, canonical_root: &Path) -> Result<Vec<DiscoveredFile>> {
    let mut out = Vec::new();
    walk_directory(input_dir, input_dir, canonical_root, None, true, &mut out)?;
    if out.is_empty() {
        bail!("No Markdown (.md) files found in {}", input_dir.display());
    }
    Ok(out)
}

fn walk_directory(
    root: &Path,
    dir: &Path,
    canonical_root: &Path,
    enclosing_parent_idx: Option<usize>,
    is_root: bool,
    out: &mut Vec<DiscoveredFile>,
) -> Result<()> {
    let entries = sorted_dir_entries(dir)?;
    let mut md_files: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();

    for (name, path, file_type) in entries {
        if is_ignored_entry(&name, file_type.is_dir()) {
            continue;
        }
        if file_type.is_symlink() {
            bail!(
                "Refusing to follow symbolic link {} inside the pushed directory",
                path.display()
            );
        }
        let canonical = resolve_inside(&path, root, canonical_root)?;
        if file_type.is_file() && has_md_extension(&name) {
            md_files.push((name, path, canonical));
        } else if file_type.is_dir() {
            subdirs.push((name, path));
        }
    }

    // If this directory has its own `index.md` (and wasn't already registered by
    // the parent directory), register it first so siblings and subdirectories
    // attach below it.
    let container_idx = if is_root {
        if let Some(pos) = md_files.iter().position(|(name, ..)| is_index_md(name)) {
            let (_, index_path, resolved_path) = md_files.remove(pos);
            let idx = out.len();
            out.push(DiscoveredFile {
                rel_path: relative_portable(root, &index_path)?,
                abs_path: index_path,
                resolved_path,
                parent_idx: enclosing_parent_idx,
            });
            Some(idx)
        } else {
            enclosing_parent_idx
        }
    } else {
        // Non-root directories passed to `walk_directory` already had their
        // container page (`sub/index.md` or `sub.md`) registered by the caller,
        // so strip `index.md` if present to avoid registering it twice.
        md_files.retain(|(name, ..)| !is_index_md(name));
        enclosing_parent_idx
    };

    // Register non-index `.md` files in lexicographical order, keeping a lookup
    // by lowercase stem so `foo.md` can serve as the container page of `foo/`.
    let mut stem_to_idx: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for (name, path, resolved_path) in md_files {
        let rel_path = relative_portable(root, &path)?;
        let idx = out.len();
        if let Some(stem) = Path::new(&name).file_stem().and_then(|s| s.to_str()) {
            stem_to_idx.insert(stem.to_lowercase(), (idx, rel_path.clone()));
        }
        out.push(DiscoveredFile {
            abs_path: path,
            resolved_path,
            rel_path,
            parent_idx: container_idx,
        });
    }

    // Process subdirectories in lexicographical order.
    for (sub_name, sub_path) in subdirs {
        if !dir_contains_markdown(&sub_path)? {
            continue;
        }
        let sub_index = sub_path.join("index.md");
        let has_sub_index = match std::fs::symlink_metadata(&sub_index) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "Refusing to follow symbolic link {} inside the pushed directory",
                        sub_index.display()
                    );
                }
                meta.is_file()
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to inspect {}", sub_index.display()));
            }
        };
        let paired_sibling = stem_to_idx.get(&sub_name.to_lowercase()).cloned();

        match (paired_sibling, has_sub_index) {
            (Some((_, sibling_rel)), true) => {
                let index_rel = relative_portable(root, &sub_index)?;
                bail!(
                    "Ambiguous container page for directory {:?}: both {sibling_rel:?} and \
                     {index_rel:?} exist; keep one of them",
                    relative_portable(root, &sub_path)?
                );
            }
            (Some((sibling_idx, _)), false) => {
                walk_directory(
                    root,
                    &sub_path,
                    canonical_root,
                    Some(sibling_idx),
                    false,
                    out,
                )?;
            }
            (None, true) => {
                let idx = out.len();
                out.push(DiscoveredFile {
                    rel_path: relative_portable(root, &sub_index)?,
                    resolved_path: resolve_inside(&sub_index, root, canonical_root)?,
                    abs_path: sub_index,
                    parent_idx: container_idx,
                });
                walk_directory(root, &sub_path, canonical_root, Some(idx), false, out)?;
            }
            (None, false) => {
                let sub_rel = relative_portable(root, &sub_path)?;
                bail!(
                    "Subdirectory {sub_rel:?} contains Markdown files without a container page \
                     of its own: add \"{sub_rel}/index.md\" or \"{sub_rel}.md\""
                );
            }
        }
    }

    Ok(())
}

// ── Frontmatter, title & body parsing ───────────────────────────────────────

fn parse_push_frontmatter(rel_path: &str, yaml: Option<&str>) -> Result<ConfluenceFrontmatter> {
    let Some(yaml) = yaml else {
        return Ok(ConfluenceFrontmatter::default());
    };
    let mut value: serde_norway::Value = serde_norway::from_str(yaml)
        .with_context(|| format!("{rel_path}: failed to parse YAML frontmatter"))?;
    if value.is_null() {
        return Ok(ConfluenceFrontmatter::default());
    }
    if let serde_norway::Value::Mapping(mapping) = &mut value {
        match mapping.get("type").and_then(serde_norway::Value::as_str) {
            Some("jira") => {
                bail!("{rel_path}: cannot push a `type: jira` document as a Confluence page")
            }
            Some("confluence") | None => {}
            Some(other) => {
                bail!("{rel_path}: expected `type: confluence` frontmatter, got `type: {other}`")
            }
        }
        check_frontmatter_keys(mapping).with_context(|| format!("in {rel_path}"))?;
        mapping.remove("type");
        mapping.retain(|_, v| !v.is_null());
    }
    let mut fm: ConfluenceFrontmatter = serde_norway::from_value(value)
        .with_context(|| format!("{rel_path}: failed to parse Confluence frontmatter"))?;
    fm.keep_text_as_written(yaml);
    if fm.content_type == ConfluenceContentType::BlogPost {
        bail!(
            "{rel_path}: blog post documents (`content_type: blogpost`) cannot be pushed in a \
             page tree; use `confluence blog create` or `confluence blog write`"
        );
    }
    Ok(fm)
}

fn plain_text_of_nodes(nodes: &[AdfNode]) -> String {
    let mut out = String::new();
    for node in nodes {
        if let Some(text) = &node.text {
            out.push_str(text);
        }
        if node.node_type == "hardBreak" {
            out.push(' ');
        }
        if let Some(children) = &node.content {
            out.push_str(&plain_text_of_nodes(children));
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of the first node of `adf`, if it is a level 1 heading with some.
fn leading_h1_text(adf: &AdfDocument) -> Option<String> {
    let first = adf.content.first()?;
    if first.node_type != "heading" {
        return None;
    }
    let level = first
        .attrs
        .as_ref()
        .and_then(|a| a.get("level"))
        .and_then(Value::as_u64)?;
    if level != 1 {
        return None;
    }
    let text = plain_text_of_nodes(first.content.as_deref().unwrap_or_default());
    (!text.is_empty()).then_some(text)
}

/// `body` converted as it was before its images among text became inline media,
/// if it holds any.
fn titled_adf(body: &str, inline_urls: &BTreeMap<usize, String>) -> Option<AdfDocument> {
    if inline_urls.is_empty() {
        return None;
    }
    warnings::probe(|| markdown_to_adf(body)).0.ok()
}

/// Takes the leading level 1 heading off `adf` and returns its text, as the
/// title. `titled` is the same body converted as it was before an image among
/// text became inline media: where the heading holds one, its title is still
/// made of the image's alt text, as the link it was.
fn extract_leading_h1(adf: &mut AdfDocument, titled: Option<&AdfDocument>) -> Option<String> {
    let text = leading_h1_text(titled.unwrap_or(adf))?;
    adf.content
        .first()
        .filter(|first| first.node_type == "heading")?;
    adf.content.remove(0);
    Some(text)
}

fn fallback_title(discovered: &DiscoveredFile, canonical_root: &Path) -> String {
    let file_name = discovered
        .abs_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Page");
    if is_index_md(file_name) {
        let dir_name = if discovered.rel_path.eq_ignore_ascii_case("index.md") {
            canonical_root.file_name().and_then(|s| s.to_str())
        } else {
            discovered
                .abs_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
        };
        dir_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Index")
            .to_string()
    } else {
        Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Page")
            .to_string()
    }
}

fn parse_status(rel_path: &str, raw: Option<&str>) -> Result<PageStatus> {
    match raw.map(str::trim) {
        None | Some("") => Ok(PageStatus::Current),
        Some(s) if s.eq_ignore_ascii_case(HISTORICAL_STATUS) => Ok(PageStatus::Current),
        Some(s) => PageStatus::parse(s).ok_or_else(|| {
            anyhow::anyhow!(
                "{rel_path}: unsupported frontmatter `status: {s}` (use `current` or `draft`)"
            )
        }),
    }
}

// ── Local image & internal link resolution ──────────────────────────────────

fn is_remote_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.starts_with("//") {
        return true;
    }
    let Some((scheme, _)) = trimmed.split_once(':') else {
        return false;
    };
    // Single ASCII letters (`C:\...`) are Windows drive letters, not URI schemes.
    scheme.len() >= 2
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// `sha256:<hex>` of `content`, as the manifest records an attachment.
fn content_sha256(content: &[u8]) -> String {
    format!("sha256:{}", hex_encode(&Sha256::digest(content)))
}

/// The content of `image` to upload, read from the file that was checked, if
/// that still holds what was hashed to plan the upload.
fn read_planned_image(image: &LocalImage) -> Result<CheckedFile> {
    let file = read_image_file(&image.local_path)?;
    if content_sha256(file.content()) != image.sha256 {
        bail!(
            "{} changed after it was checked, so it was not uploaded; run the push again",
            display_path(&image.local_path)
        );
    }
    Ok(file)
}

/// The local image `raw_url`, named by the page `rel_md`, to be attached.
///
/// Which files a page may name is decided by [`resolve_image_file`], as for
/// `--upload-images`: a path relative to the page's directory that stays
/// inside the pushed one.
fn resolve_local_image(
    rel_md: &str,
    md_dir: &Path,
    canonical_root: &Path,
    raw_url: &str,
) -> Result<LocalImage> {
    let file = resolve_image_file(
        raw_url,
        &ImageDir {
            base: md_dir,
            root: canonical_root,
            base_name: "the Markdown file's directory",
            root_name: "the pushed directory",
        },
    )
    .map_err(|err| anyhow::anyhow!("{rel_md}: {err:#}"))?;
    // `canonical_root` was resolved when the push began. The resolver resolves
    // it again, and so would follow a link put there since.
    if !file.path.starts_with(canonical_root) {
        bail!(
            "{rel_md}: Refusing the local image `{raw_url}`: the pushed directory is no longer {}",
            display_path(canonical_root)
        );
    }
    let filename = file
        .written
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("{rel_md}: local image {raw_url:?} has no valid filename"))?
        .to_string();
    // Read again for the upload, one image at a time: a folder's worth is not
    // held in memory, nor open.
    let checked =
        read_image_file(&file.path).map_err(|err| anyhow::anyhow!("{rel_md}: {err:#}"))?;
    let sha256 = content_sha256(checked.content());
    Ok(LocalImage {
        key_lower: filename.to_lowercase(),
        filename,
        local_path: file.path,
        sha256,
    })
}

fn collect_local_image_urls(nodes: &[AdfNode], out: &mut Vec<String>) {
    for node in nodes {
        if node.node_type == "media" {
            if let Some(attrs) = node.attrs.as_ref().and_then(Value::as_object) {
                let is_ext = attrs.get("type").and_then(Value::as_str) == Some("external");
                if let Some(url) = attrs.get("url").and_then(Value::as_str).filter(|_| is_ext) {
                    if !url.is_empty() && !is_remote_url(url) {
                        out.push(url.to_string());
                    }
                }
            }
        }
        if let Some(children) = &node.content {
            collect_local_image_urls(children, out);
        }
    }
}

/// Warns of the local images of `body` that push does not upload, which are
/// the ones inside a link: such an image keeps only its alt text, or with none
/// its address. `blocks` holds the paths of the images on lines of their own,
/// once for each. An image among text is written as inline media before this,
/// and a file image is of no local path.
fn report_unuploaded_local_images(rel_path: &str, body: &str, blocks: &[String]) {
    let mut unmatched: Vec<&str> = blocks.iter().map(String::as_str).collect();
    for image in find_image_refs(body) {
        let Some(read) = read_image(&body[image.start..]) else {
            continue;
        };
        let url = read.url.trim();
        // A file image is found by its `id`, whatever its address.
        let file = image.attrs.as_ref().is_some_and(is_file_image);
        if file || !matches!(classify_target(url), ImageTarget::LocalPath(_)) {
            continue;
        }
        if let Some(block) = unmatched.iter().position(|block| *block == url) {
            unmatched.swap_remove(block);
            continue;
        }
        warnings::report(format!(
            "{rel_path}: the image {url:?} is inside a link, which keeps only its alt text (or \
             with none, the image's address), so it is not uploaded; put it on a line of its own \
             to publish it"
        ));
    }
}

/// What an image among text takes for its `id` until its file is uploaded:
/// this and the number of the image among those of the page.
const INLINE_IMAGE_ID_PREFIX: &str = "jiraiya-push-inline-";

/// A local image of a page that is not a file image: one the conversion reads
/// as a block image, or as a link to its path when it is among text.
struct LocalPathImage {
    start: usize,
    end: usize,
    alt: String,
    attrs: Option<Attrs>,
    /// The address, as the converted body holds it.
    url: String,
}

/// The local images of `body` that name a path and no file, in order.
fn local_path_images(body: &str) -> Vec<LocalPathImage> {
    find_image_refs(body)
        .into_iter()
        .filter_map(|image| {
            let url = read_image(&body[image.start..])?.url.trim().to_string();
            let file = image.attrs.as_ref().is_some_and(is_file_image);
            (!file && matches!(classify_target(&url), ImageTarget::LocalPath(_))).then(|| {
                LocalPathImage {
                    start: image.start,
                    end: image.end,
                    alt: image.alt.to_string(),
                    attrs: image.attrs,
                    url,
                }
            })
        })
        .collect()
}

/// `body` with each of `images` that `take` accepts, by its number, written
/// as the file image it becomes once uploaded: `![alt](){type=file id=… }`,
/// with a placeholder `id`. As `--upload-images` writes one.
fn with_file_images(body: &str, images: &[LocalPathImage], take: impl Fn(usize) -> bool) -> String {
    let mut out = String::with_capacity(body.len());
    let mut copied = 0;
    for (number, image) in images.iter().enumerate() {
        if !take(number) || image.start < copied {
            continue;
        }
        let media = MediaRef {
            media_id: inline_image_id(number),
            collection: String::new(),
        };
        out.push_str(&body[copied..image.start]);
        out.push_str(&format!("![{}]()", image.alt));
        out.push_str(&media_attr_block(&media, image.attrs.as_ref()));
        copied = image.end;
    }
    out.push_str(&body[copied..]);
    out
}

fn inline_image_id(number: usize) -> String {
    format!("{INLINE_IMAGE_ID_PREFIX}{number}")
}

/// The number of the image that `node` stands for, if it is a `mediaInline`
/// with a placeholder `id` ([`with_file_images`]).
fn inline_placeholder(node: &AdfNode) -> Option<usize> {
    if node.node_type != "mediaInline" {
        return None;
    }
    node.attrs
        .as_ref()?
        .get("id")?
        .as_str()?
        .strip_prefix(INLINE_IMAGE_ID_PREFIX)?
        .parse()
        .ok()
}

/// The numbers of the placeholder images of `nodes` that hold nothing else:
/// one with a mark (a link around the image, say) is not among them.
fn collect_inline_placeholders(nodes: &[AdfNode], out: &mut Vec<usize>) {
    for node in nodes {
        if let Some(number) = inline_placeholder(node) {
            if node.marks.as_ref().is_none_or(Vec::is_empty) {
                out.push(number);
            }
        }
        if let Some(children) = &node.content {
            collect_inline_placeholders(children, out);
        }
    }
}

/// Converts `body` to ADF, with each local image among text written as inline
/// media, to be uploaded like one on a line of its own. Returns the body that
/// was converted, and the address of each image so written, by its number.
///
/// The conversion decides which images are among text, by reading each as a
/// file image: one that comes out as a `mediaInline` with nothing around it is
/// written so; every other stays as it is, a block image, or a link to its
/// path, and the conversion warns of it, as it keeps only the alt text of one
/// inside a link.
fn body_with_inline_images(body: &str) -> (String, BTreeMap<usize, String>) {
    let images = local_path_images(body);
    if images.is_empty() {
        return (body.to_string(), BTreeMap::new());
    }
    // A conversion that only finds out what each reads as: what it warns of is
    // said by the one that follows.
    let (probed, _) =
        warnings::probe(|| markdown_to_adf(&with_file_images(body, &images, |_| true)));
    let mut among_text = Vec::new();
    if let Ok(probed) = probed {
        collect_inline_placeholders(&probed.content, &mut among_text);
    }
    among_text.sort_unstable();
    among_text.dedup();
    if among_text.is_empty() {
        return (body.to_string(), BTreeMap::new());
    }
    let converted = with_file_images(body, &images, |number| among_text.contains(&number));
    let urls = among_text
        .into_iter()
        .filter_map(|number| Some((number, images.get(number)?.url.clone())))
        .collect();
    (converted, urls)
}

/// `nodes` without the placeholder images of `inline_images`, which name no
/// file yet.
fn remove_inline_placeholders(nodes: &mut Vec<AdfNode>, inline_images: &BTreeMap<String, String>) {
    nodes.retain(|node| {
        let id = node.attrs.as_ref().and_then(|a| a.get("id")?.as_str());
        !(node.node_type == "mediaInline" && id.is_some_and(|id| inline_images.contains_key(id)))
    });
    for node in nodes {
        if let Some(children) = &mut node.content {
            remove_inline_placeholders(children, inline_images);
        }
    }
}

/// The body of `page` as it is before its images are uploaded: what the checks
/// that look for media it holds already read.
fn adf_before_upload(page: &ParsedPage) -> AdfDocument {
    let mut doc = page.raw_adf.clone();
    remove_inline_placeholders(&mut doc.content, &page.inline_images);
    doc
}

fn collect_link_hrefs(nodes: &[AdfNode], out: &mut Vec<String>) {
    for node in nodes {
        for mark in node.marks.iter().flatten() {
            if mark.mark_type == "link" {
                if let Some(href) = mark
                    .attrs
                    .as_ref()
                    .and_then(|a| a.get("href"))
                    .and_then(Value::as_str)
                {
                    out.push(href.to_string());
                }
            }
        }
        if let Some(children) = &node.content {
            collect_link_hrefs(children, out);
        }
    }
}

/// Lexically resolves `target_rel` relative to the directory of `from_rel`
/// (both `/`-separated relative paths under `input_dir`). Returns `None` if
/// `..` climbs above `input_dir`.
fn resolve_relative_portable(from_rel: &str, target_rel: &str) -> Option<String> {
    let mut stack: Vec<&str> = match from_rel.rfind('/') {
        Some(idx) => from_rel[..idx]
            .split('/')
            .filter(|s| !s.is_empty())
            .collect(),
        None => Vec::new(),
    };
    let normalized = portable_path(target_rel);
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            part => stack.push(part),
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

fn resolve_internal_links(
    rel_md: &str,
    adf: &AdfDocument,
    by_rel_path: &BTreeMap<String, usize>,
) -> Result<Vec<InternalLink>> {
    let mut hrefs = Vec::new();
    collect_link_hrefs(&adf.content, &mut hrefs);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_href in hrefs {
        if !seen.insert(raw_href.clone()) {
            continue;
        }
        let trimmed = raw_href.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with('/')
            || is_remote_url(trimmed)
        {
            continue;
        }
        let (before_frag, fragment) = match trimmed.split_once('#') {
            Some((p, f)) => (p, Some(f.to_string())),
            None => (trimmed, None),
        };
        if before_frag.contains('?') || !has_md_extension(before_frag) {
            continue;
        }
        let candidates =
            std::iter::once(before_frag.to_string()).chain(percent_decode(before_frag));
        let mut matched: Option<usize> = None;
        let mut last_resolved: Option<String> = None;
        for cand in candidates {
            let Some(resolved) = resolve_relative_portable(rel_md, &cand) else {
                bail!(
                    "{rel_md}: relative Markdown link {raw_href:?} resolves outside the pushed directory"
                );
            };
            if let Some(&idx) = by_rel_path.get(&resolved) {
                matched = Some(idx);
                break;
            }
            // Case-insensitive fallback for case-insensitive filesystems.
            if let Some((_, &idx)) = by_rel_path
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&resolved))
            {
                matched = Some(idx);
                break;
            }
            last_resolved = Some(resolved);
        }
        let Some(target_idx) = matched else {
            bail!(
                "{rel_md}: relative Markdown link {raw_href:?} does not match any Markdown file \
                 in the pushed directory (resolved to {:?})",
                last_resolved.unwrap_or_else(|| before_frag.to_string())
            );
        };
        out.push(InternalLink {
            raw_href,
            target_idx,
            fragment,
        });
    }
    Ok(out)
}

// ── ADF materialization ─────────────────────────────────────────────────────

fn page_link_url(
    instance_url: &str,
    space_key: &str,
    target_page_id: &str,
    fragment: Option<&str>,
) -> String {
    let base = instance_url.trim_end_matches('/');
    match fragment {
        Some(frag) => format!("{base}/wiki/spaces/{space_key}/pages/{target_page_id}#{frag}"),
        None => format!("{base}/wiki/spaces/{space_key}/pages/{target_page_id}"),
    }
}

fn materialize_adf(
    page: &ParsedPage,
    file_ids: &BTreeMap<String, String>,
    owner_page_id: &str,
    instance_url: &str,
    space_key: &str,
    page_ids: &[Option<String>],
) -> AdfDocument {
    let link_map: BTreeMap<&str, String> = page
        .md_links
        .iter()
        .map(|link| {
            let target_id = page_ids
                .get(link.target_idx)
                .and_then(Option::as_deref)
                .unwrap_or("0");
            let rewritten =
                page_link_url(instance_url, space_key, target_id, link.fragment.as_deref());
            (link.raw_href.as_str(), rewritten)
        })
        .collect();

    let mut doc = page.raw_adf.clone();
    rewrite_nodes(
        &mut doc.content,
        &MediaTargets {
            image_url_to_key: &page.image_url_to_key,
            inline_images: &page.inline_images,
            file_ids,
            owner_page_id,
        },
        &link_map,
    );
    doc
}

/// Where each local image of a page ends up.
struct MediaTargets<'a> {
    image_url_to_key: &'a BTreeMap<String, String>,
    /// The key of each image among text, by its placeholder `id`.
    inline_images: &'a BTreeMap<String, String>,
    file_ids: &'a BTreeMap<String, String>,
    owner_page_id: &'a str,
}

fn rewrite_nodes(
    nodes: &mut [AdfNode],
    targets: &MediaTargets<'_>,
    link_map: &BTreeMap<&str, String>,
) {
    let MediaTargets {
        image_url_to_key,
        inline_images,
        file_ids,
        owner_page_id,
    } = *targets;
    for node in nodes {
        if node.node_type == "mediaInline" {
            let key = node
                .attrs
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|attrs| attrs.get("id").and_then(Value::as_str))
                .and_then(|id| inline_images.get(id));
            if let Some(key) = key {
                let file_id = file_ids.get(key).map_or(PREVIEW_FILE_ID, String::as_str);
                if let Some(Value::Object(attrs)) = &mut node.attrs {
                    attrs.insert("type".to_string(), json!("image"));
                    attrs.insert("id".to_string(), json!(file_id));
                    attrs.insert(
                        "collection".to_string(),
                        json!(format!("contentId-{owner_page_id}")),
                    );
                }
            }
        }
        if node.node_type == "media" {
            let matched_key = node
                .attrs
                .as_ref()
                .and_then(Value::as_object)
                .filter(|attrs| attrs.get("type").and_then(Value::as_str) == Some("external"))
                .and_then(|attrs| attrs.get("url").and_then(Value::as_str))
                .and_then(|url| image_url_to_key.get(url))
                .cloned();
            if let Some(key) = matched_key {
                let file_id = file_ids.get(&key).map_or(PREVIEW_FILE_ID, String::as_str);
                if let Some(Value::Object(attrs)) = &mut node.attrs {
                    attrs.remove("url");
                    attrs.insert("type".to_string(), json!("file"));
                    attrs.insert("id".to_string(), json!(file_id));
                    attrs.insert(
                        "collection".to_string(),
                        json!(format!("contentId-{owner_page_id}")),
                    );
                }
            }
        }
        if let Some(marks) = &mut node.marks {
            rewrite_marks(marks, link_map);
        }
        if let Some(children) = &mut node.content {
            rewrite_nodes(children, targets, link_map);
        }
    }
}

fn rewrite_marks(marks: &mut [AdfMark], link_map: &BTreeMap<&str, String>) {
    for mark in marks {
        if mark.mark_type == "link" {
            if let Some(Value::Object(attrs)) = &mut mark.attrs {
                if let Some(rewritten) = attrs
                    .get("href")
                    .and_then(Value::as_str)
                    .and_then(|href| link_map.get(href))
                {
                    attrs.insert("href".to_string(), json!(rewritten));
                }
            }
        }
    }
}

/// Server-populated dimension flags for a `mediaSingle` -> `media { type: "file" }`
/// node in `written`: whether the written node omitted outer `width`/`widthType`
/// and inner `width`/`height`.
#[derive(Debug, Clone, Copy)]
struct UnsizedMediaFlags {
    outer_width: bool,
    inner_width: bool,
    inner_height: bool,
}

/// For each file `id`, in document order, whether each `mediaInline` of it
/// that was written omitted `width` and `height`. A file can be shown at one
/// size in one place and at its own in another, so each is told apart, by its
/// place among those of the file.
type InlineSizes = BTreeMap<String, Vec<(bool, bool)>>;

/// For each file `id`, in document order, the [`UnsizedMediaFlags`] of each
/// block image (`mediaSingle` > `media`) of it that was written, told apart by
/// place as [`InlineSizes`] are (rust-works/jiraiya#988).
type BlockSizes = BTreeMap<String, Vec<UnsizedMediaFlags>>;

fn collect_written_media_and_links(
    nodes: &[AdfNode],
    block_sizes: &mut BlockSizes,
    inline_sizes: &mut InlineSizes,
    written_hrefs: &mut BTreeSet<String>,
) {
    for node in nodes {
        for mark in node.marks.iter().flatten() {
            if mark.mark_type == "link" {
                if let Some(href) = mark
                    .attrs
                    .as_ref()
                    .and_then(|a| a.get("href"))
                    .and_then(Value::as_str)
                {
                    written_hrefs.insert(href.to_string());
                }
            }
        }
        if node.node_type == "mediaInline" {
            if let Some(attrs) = node.attrs.as_ref().and_then(Value::as_object) {
                if let Some(id) = attrs.get("id").and_then(Value::as_str) {
                    let no_w = !attrs.contains_key("width");
                    let no_h = !attrs.contains_key("height");
                    inline_sizes
                        .entry(id.to_string())
                        .or_default()
                        .push((no_w, no_h));
                }
            }
        }
        if node.node_type == "mediaSingle" {
            let outer_attrs = node.attrs.as_ref().and_then(Value::as_object);
            let no_outer_width = outer_attrs
                .is_none_or(|a| !a.contains_key("width") && !a.contains_key("widthType"));
            for child in node.content.as_deref().unwrap_or_default() {
                if child.node_type == "media" {
                    if let Some(m_attrs) = child.attrs.as_ref().and_then(Value::as_object) {
                        if m_attrs.get("type").and_then(Value::as_str) == Some("file") {
                            if let Some(id) = m_attrs.get("id").and_then(Value::as_str) {
                                let no_w = !m_attrs.contains_key("width");
                                let no_h = !m_attrs.contains_key("height");
                                block_sizes.entry(id.to_string()).or_default().push(
                                    UnsizedMediaFlags {
                                        outer_width: no_outer_width,
                                        inner_width: no_w,
                                        inner_height: no_h,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some(children) = &node.content {
            collect_written_media_and_links(children, block_sizes, inline_sizes, written_hrefs);
        }
    }
}

/// Canonicalizes `{base}/wiki/spaces/{space}/pages/{id}/{title_slug}[#{frag}]`
/// back to `{base}/wiki/spaces/{space}/pages/{id}[#{frag}]` when `written_hrefs`
/// contains that exact slugless page URL. Confluence Cloud inserts the target
/// page's title slug before `#fragment` when storing page links.
fn canonicalize_confluence_page_href(
    href: &str,
    base: &str,
    written_hrefs: &BTreeSet<String>,
) -> Option<String> {
    let rest = href.strip_prefix(base)?.strip_prefix("/wiki/spaces/")?;
    let (before_frag, frag) = match rest.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (rest, None),
    };
    let (space, after_space) = before_frag.split_once("/pages/")?;
    if space.is_empty() {
        return None;
    }
    let (page_id, _slug) = after_space.split_once('/')?;
    if page_id.is_empty() || !page_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let short = match frag {
        Some(f) => format!("{base}/wiki/spaces/{space}/pages/{page_id}#{f}"),
        None => format!("{base}/wiki/spaces/{space}/pages/{page_id}"),
    };
    written_hrefs.contains(&short).then_some(short)
}

/// Pairs each image of a stored body with the one written in its place: the
/// first of a file with the first written of it, and so on.
struct PlaceNormalizer<'a, T> {
    written: &'a BTreeMap<String, Vec<T>>,
    /// How many of each file's have been paired.
    seen: BTreeMap<String, usize>,
}

impl<'a, T: Copy> PlaceNormalizer<'a, T> {
    fn new(written: &'a BTreeMap<String, Vec<T>>) -> Self {
        Self {
            written,
            seen: BTreeMap::new(),
        }
    }

    /// What was written of the image of file `id` that the next stored one
    /// stands for. `None` if more of the file are stored than were written.
    fn next(&mut self, id: &str) -> Option<T> {
        let seen = self.seen.entry(id.to_string()).or_default();
        let written = self.written.get(id)?.get(*seen).copied();
        *seen += 1;
        written
    }
}

fn normalize_stored_value(
    value: &mut Value,
    base: &str,
    blocks: &mut PlaceNormalizer<'_, UnsizedMediaFlags>,
    inline: &mut PlaceNormalizer<'_, (bool, bool)>,
    written_hrefs: &BTreeSet<String>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                normalize_stored_value(item, base, blocks, inline, written_hrefs);
            }
        }
        Value::Object(map) => {
            if let Some(Value::Array(marks)) = map.get_mut("marks") {
                for mark in marks.iter_mut().filter_map(Value::as_object_mut) {
                    if mark.get("type").and_then(Value::as_str) == Some("link") {
                        if let Some(Value::Object(attrs)) = mark.get_mut("attrs") {
                            let replacement =
                                attrs.get("href").and_then(Value::as_str).and_then(|h| {
                                    canonicalize_confluence_page_href(h, base, written_hrefs)
                                });
                            if let Some(short) = replacement {
                                attrs.insert("href".to_string(), Value::String(short));
                            }
                        }
                    }
                }
            }
            // Confluence adds the dimensions of an image shown in a line.
            if map.get("type").and_then(Value::as_str) == Some("mediaInline") {
                if let Some(Value::Object(attrs)) = map.get_mut("attrs") {
                    let sizes = attrs
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| inline.next(id));
                    if let Some((no_width, no_height)) = sizes {
                        if no_width {
                            attrs.remove("width");
                        }
                        if no_height {
                            attrs.remove("height");
                        }
                    }
                }
            }
            if map.get("type").and_then(Value::as_str) == Some("mediaSingle") {
                let mut matched_flags: Option<UnsizedMediaFlags> = None;
                if let Some(Value::Array(children)) = map.get_mut("content") {
                    for child in children.iter_mut().filter_map(Value::as_object_mut) {
                        if child.get("type").and_then(Value::as_str) == Some("media") {
                            if let Some(Value::Object(m_attrs)) = child.get_mut("attrs") {
                                let flags = (m_attrs.get("type").and_then(Value::as_str)
                                    == Some("file"))
                                .then(|| m_attrs.get("id").and_then(Value::as_str))
                                .flatten()
                                .and_then(|id| blocks.next(id));
                                if let Some(f) = flags {
                                    matched_flags = Some(f);
                                    if f.inner_width {
                                        m_attrs.remove("width");
                                    }
                                    if f.inner_height {
                                        m_attrs.remove("height");
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(f) = matched_flags.filter(|f| f.outer_width) {
                    let _ = f;
                    if let Some(Value::Object(outer_attrs)) = map.get_mut("attrs") {
                        outer_attrs.remove("width");
                        outer_attrs.remove("widthType");
                    }
                }
            }
            if let Some(Value::Array(children)) = map.get_mut("content") {
                for child in children {
                    normalize_stored_value(child, base, blocks, inline, written_hrefs);
                }
            }
        }
        _ => {}
    }
}

/// Normalizes a Confluence-stored ADF `Value` before comparing or diffing
/// against `written`: strips image pixel dimensions (`width`, `height`,
/// `widthType`) that Confluence Cloud auto-populates on un-sized `file` media
/// nodes, and folds `/pages/{id}/{Title+Slug}#frag` links back to
/// `/pages/{id}#frag` when `written` carries that exact target link.
fn normalize_stored_for_push(stored: &Value, written: &AdfDocument, instance_url: &str) -> Value {
    let mut block_sizes = BlockSizes::new();
    let mut inline_sizes = InlineSizes::new();
    let mut written_hrefs = BTreeSet::new();
    collect_written_media_and_links(
        &written.content,
        &mut block_sizes,
        &mut inline_sizes,
        &mut written_hrefs,
    );
    let mut out = stored.clone();
    normalize_stored_value(
        &mut out,
        instance_url.trim_end_matches('/'),
        &mut PlaceNormalizer::new(&block_sizes),
        &mut PlaceNormalizer::new(&inline_sizes),
        &written_hrefs,
    );
    out
}

/// Builds the temporary Pass 1 body for a newly created page whose final body
/// must wait for Pass 2 (because it has local images to upload or forward links
/// to pages created later in Pass 1). Local `mediaSingle` image blocks are
/// omitted so no broken external URLs are sent, and unresolved forward `.md`
/// links become `#` until Pass 2 writes the real page URLs.
fn initial_create_adf(
    page: &ParsedPage,
    instance_url: &str,
    space_key: &str,
    page_ids: &[Option<String>],
) -> AdfDocument {
    let link_map: BTreeMap<&str, String> = page
        .md_links
        .iter()
        .map(|link| {
            let rewritten = match page_ids.get(link.target_idx).and_then(Option::as_deref) {
                Some(id) => page_link_url(instance_url, space_key, id, link.fragment.as_deref()),
                None => "#".to_string(),
            };
            (link.raw_href.as_str(), rewritten)
        })
        .collect();
    let mut doc = adf_before_upload(page);
    strip_local_media_and_rewrite_links(&mut doc.content, &page.image_url_to_key, &link_map);
    fill_missing_local_ids(&mut doc);
    doc
}

fn is_local_media_single(node: &AdfNode, image_url_to_key: &BTreeMap<String, String>) -> bool {
    if node.node_type != "mediaSingle" {
        return false;
    }
    node.content
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|child| {
            child.node_type == "media"
                && child
                    .attrs
                    .as_ref()
                    .and_then(Value::as_object)
                    .filter(|a| a.get("type").and_then(Value::as_str) == Some("external"))
                    .and_then(|a| a.get("url").and_then(Value::as_str))
                    .is_some_and(|url| image_url_to_key.contains_key(url))
        })
}

fn strip_local_media_and_rewrite_links(
    nodes: &mut Vec<AdfNode>,
    image_url_to_key: &BTreeMap<String, String>,
    link_map: &BTreeMap<&str, String>,
) {
    nodes.retain(|n| !is_local_media_single(n, image_url_to_key));
    let mut idx = 0;
    while idx < nodes.len() {
        if let Some(marks) = &mut nodes[idx].marks {
            rewrite_marks(marks, link_map);
        }
        let emptied_container = if let Some(children) = &mut nodes[idx].content {
            strip_local_media_and_rewrite_links(children, image_url_to_key, link_map);
            // Containers like `listItem`, `blockquote`, `panel`, `expand`, and
            // `layoutColumn` require at least one child block in ADF: if
            // stripping a local image left one empty, insert an empty paragraph.
            children.is_empty()
                && matches!(
                    nodes[idx].node_type.as_str(),
                    "listItem"
                        | "blockquote"
                        | "panel"
                        | "expand"
                        | "nestedExpand"
                        | "layoutColumn"
                        | "tableCell"
                        | "tableHeader"
                )
        } else {
            false
        };
        if emptied_container {
            if let Some(children) = &mut nodes[idx].content {
                children.push(AdfNode::paragraph(Vec::new()));
            }
        }
        idx += 1;
    }
}

// ── Space & page planning ───────────────────────────────────────────────────

fn resolve_space_key(
    explicit: Option<&str>,
    pages: &[ParsedPage],
    manifest: &BTreeMap<String, PushManifestEntry>,
    warnings: &mut Vec<String>,
) -> Result<String> {
    if let Some(space) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        for page in pages {
            let fm_space = page.frontmatter.space_key.trim();
            if !fm_space.is_empty() && !fm_space.eq_ignore_ascii_case(space) {
                warnings.push(format!(
                    "{}: frontmatter `space_key` ({fm_space:?}) was overridden by explicit space \
                     {space:?}",
                    page.discovered.rel_path
                ));
            }
        }
        return Ok(space.to_string());
    }

    let mut found: Vec<String> = Vec::new();
    for page in pages {
        let fm_space = page.frontmatter.space_key.trim();
        if !fm_space.is_empty()
            && !found
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(fm_space))
        {
            found.push(fm_space.to_string());
        }
    }
    if found.is_empty() {
        for entry in manifest.values() {
            if let Some(ms) = entry
                .space_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !found
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(ms))
                {
                    found.push(ms.to_string());
                }
            }
        }
    }
    match found.as_slice() {
        [only] => Ok(only.clone()),
        [] => bail!(
            "Space key is required: pass `--space <KEY>` (`space_key` over MCP), or set \
             `space_key:` in frontmatter"
        ),
        many => bail!(
            "Multiple `space_key` values found across files ({}); pass `--space <KEY>` \
             (`space_key` over MCP) to choose one target space",
            many.join(", ")
        ),
    }
}

fn parse_all_pages(
    discovered: Vec<DiscoveredFile>,
    canonical_root: &Path,
    options: &PushOptions,
) -> Result<Vec<ParsedPage>> {
    let by_rel_path: BTreeMap<String, usize> = discovered
        .iter()
        .enumerate()
        .map(|(idx, d)| (d.rel_path.clone(), idx))
        .collect();

    let mut out = Vec::with_capacity(discovered.len());
    let mut titles_seen: BTreeMap<String, String> = BTreeMap::new();

    for item in discovered {
        // A link put in the way since the walk is refused, not followed.
        let raw = read_resolved_to_string(&item.resolved_path)
            .with_context(|| format!("Failed to read {}", item.abs_path.display()))?;
        let (yaml, body) =
            split_frontmatter(strip_bom(&raw)).with_context(|| format!("in {}", item.rel_path))?;
        let fm = parse_push_frontmatter(&item.rel_path, yaml)?;

        // A local image among text is read as inline media, to be uploaded.
        let (converted_body, inline_urls) = body_with_inline_images(&body);
        let mut raw_adf =
            markdown_to_adf(&converted_body).with_context(|| format!("in {}", item.rel_path))?;
        check_attributes(&raw_adf).with_context(|| format!("in {}", item.rel_path))?;

        let base_title = if !fm.title.trim().is_empty() {
            fm.title.clone()
        } else if let Some(h1_title) = extract_leading_h1(
            &mut raw_adf,
            // The title is not made of an image that is inline media now.
            titled_adf(&body, &inline_urls).as_ref(),
        ) {
            h1_title
        } else {
            fallback_title(&item, canonical_root)
        };
        let title = match options.title_prefix.as_deref() {
            Some(prefix) => format!("{prefix}{base_title}"),
            None => base_title,
        };
        check_page_title(&title).with_context(|| format!("in {}", item.rel_path))?;

        let title_key = title.trim().to_lowercase();
        if let Some(other_path) = titles_seen.insert(title_key, item.rel_path.clone()) {
            bail!(
                "Duplicate page title {:?} in {} and {}: Confluence allows only one page per \
                 title in a space, ignoring case",
                title,
                other_path,
                item.rel_path
            );
        }

        let status = parse_status(&item.rel_path, fm.status.as_deref())?;

        // Resolve local images referenced by this page.
        let mut raw_urls = Vec::new();
        collect_local_image_urls(&raw_adf.content, &mut raw_urls);
        let md_dir = item.abs_path.parent().unwrap_or(canonical_root);
        let mut local_images: Vec<LocalImage> = Vec::new();
        let mut by_key_lower: BTreeMap<String, usize> = BTreeMap::new();
        let mut image_url_to_key: BTreeMap<String, String> = BTreeMap::new();
        let raw_urls_block = raw_urls.clone();
        let mut inline_numbers = Vec::new();
        collect_inline_placeholders(&raw_adf.content, &mut inline_numbers);
        let inline_found: Vec<(String, String)> = inline_numbers
            .into_iter()
            .filter_map(|number| Some((inline_image_id(number), inline_urls.get(&number)?.clone())))
            .collect();
        raw_urls.extend(inline_found.iter().map(|(_, url)| url.clone()));
        for raw_url in raw_urls {
            if image_url_to_key.contains_key(&raw_url) {
                continue;
            }
            let resolved = resolve_local_image(&item.rel_path, md_dir, canonical_root, &raw_url)?;
            if let Some(&existing_idx) = by_key_lower.get(&resolved.key_lower) {
                let prev = &local_images[existing_idx];
                if prev.local_path != resolved.local_path {
                    bail!(
                        "{}: references two different local files with the same attachment \
                         filename {:?} ({} and {}); a Confluence page holds at most one \
                         attachment per filename",
                        item.rel_path,
                        resolved.filename,
                        display_path(&prev.local_path),
                        display_path(&resolved.local_path)
                    );
                }
                image_url_to_key.insert(raw_url, prev.key_lower.clone());
            } else {
                let idx = local_images.len();
                image_url_to_key.insert(raw_url, resolved.key_lower.clone());
                by_key_lower.insert(resolved.key_lower.clone(), idx);
                local_images.push(resolved);
            }
        }

        let inline_images: BTreeMap<String, String> = inline_found
            .into_iter()
            .filter_map(|(id, url)| Some((id, image_url_to_key.get(&url)?.clone())))
            .collect();

        report_unuploaded_local_images(&item.rel_path, &converted_body, &raw_urls_block);

        let md_links = resolve_internal_links(&item.rel_path, &raw_adf, &by_rel_path)?;

        let uses_fm_parent = item.parent_idx.is_none() && options.parent_id.is_none();
        let site = DocumentSite {
            creates: Creates::Page,
            instance: fm.instance.trim().to_string(),
            parent: fm
                .parent_id
                .clone()
                .filter(|id| uses_fm_parent && !id.trim().is_empty()),
        };

        out.push(ParsedPage {
            discovered: item,
            frontmatter: fm,
            title,
            status,
            raw_adf,
            source_body: body,
            local_images,
            image_url_to_key,
            inline_images,
            md_links,
            site,
        });
    }

    Ok(out)
}

/// Plans a push of `options.input_dir`.
///
/// When `api` is `Some`, validates space, parent, titles, existing pages,
/// attachments, inline-comment anchors and editor drafts on Confluence; when
/// `api` is `None` (an offline dry run without credentials), validates all
/// local files, ADF schemas, images and internal links offline.
pub async fn plan_push(api: Option<&ConfluenceApi>, options: PushOptions) -> Result<PushPlan> {
    check_version_message(options.version_message.as_deref())?;
    if let Some(space) = &options.space_key {
        if space.trim().is_empty() {
            bail!("The space key must not be blank");
        }
    }
    if let Some(parent) = &options.parent_id {
        if parent.trim().is_empty() {
            bail!("The parent ID must not be blank");
        }
    }
    if let Some(api) = api {
        api.require_bodies("Pushing a local Markdown folder to Confluence")?;
    }

    let meta = std::fs::metadata(&options.input_dir)
        .with_context(|| format!("Failed to access directory {}", options.input_dir.display()))?;
    if !meta.is_dir() {
        bail!("{} is not a directory", options.input_dir.display());
    }
    let canonical_root = std::fs::canonicalize(&options.input_dir)
        .with_context(|| format!("Failed to resolve {}", options.input_dir.display()))?;

    let loaded_manifest = read_manifest_in(&options.input_dir, &canonical_root)?;
    let path_to_manifest_id: BTreeMap<String, (String, PushManifestEntry)> = loaded_manifest
        .iter()
        .map(|(id, entry)| (entry.path.clone(), (id.clone(), entry.clone())))
        .collect();

    let mut warnings = Vec::new();
    let discovered = discover_tree(&options.input_dir, &canonical_root)?;
    let discovered_paths: BTreeSet<&str> = discovered.iter().map(|d| d.rel_path.as_str()).collect();
    for (id, entry) in &loaded_manifest {
        if !discovered_paths.contains(entry.path.as_str()) {
            warnings.push(format!(
                "manifest.json entry for page {id} ({:?}) has no local Markdown file; the remote \
                 page is left untouched",
                entry.path
            ));
        }
    }

    let parsed_pages = parse_all_pages(discovered, &canonical_root, &options)?;
    let space_key = resolve_space_key(
        options.space_key.as_deref(),
        &parsed_pages,
        &loaded_manifest,
        &mut warnings,
    )?;

    // Match each parsed page to its existing page ID from `manifest.json` (if any).
    let mut known_ids: Vec<Option<String>> = Vec::with_capacity(parsed_pages.len());
    for page in &parsed_pages {
        let fm_id = page.frontmatter.page_id.trim();
        if let Some((manifest_id, _)) = path_to_manifest_id.get(&page.discovered.rel_path) {
            if !fm_id.is_empty() && fm_id != manifest_id {
                bail!(
                    "{}: frontmatter `page_id` is {fm_id}, which disagrees with \
                     manifest.json ({manifest_id})",
                    page.discovered.rel_path
                );
            }
            known_ids.push(Some(manifest_id.clone()));
        } else {
            if !fm_id.is_empty() {
                warnings.push(format!(
                    "{}: frontmatter `page_id: {fm_id}` is ignored because the file is not in \
                     manifest.json; a new page will be created",
                    page.discovered.rel_path
                ));
            }
            known_ids.push(None);
        }
    }

    let instance_url = api.map_or("https://example.invalid", ConfluenceApi::instance_url);

    // Check site & space & explicit `--parent` when connected.
    let space_id = if let Some(api) = api {
        for (idx, page) in parsed_pages.iter().enumerate() {
            if known_ids[idx].is_none() {
                // `DocumentSite::check` emits warnings via `warnings::report`; capture
                // cross-site errors cleanly with the file path.
                page.site
                    .check(instance_url)
                    .with_context(|| format!("in {}", page.discovered.rel_path))?;
            } else if !page.frontmatter.instance.trim().is_empty()
                && !same_site(&page.frontmatter.instance, instance_url)
            {
                bail!(
                    "{}: frontmatter `instance` is {}, which does not match target site \
                     {instance_url}",
                    page.discovered.rel_path,
                    page.frontmatter.instance
                );
            }
        }
        let sid = api.resolve_space_id(&space_key).await?;
        if let Some(parent_id) = options.parent_id.as_deref() {
            api.check_parent("page", parent_id, &space_key, &sid)
                .await?;
        }
        Some(sid)
    } else {
        None
    };

    // Set of page IDs belonging to pages in this push (so renaming page A to a
    // title nobody else outside holds works cleanly; local duplicate titles were
    // already rejected above).
    let pushed_id_set: BTreeSet<&str> = known_ids.iter().filter_map(Option::as_deref).collect();

    let mut planned_pages = Vec::with_capacity(parsed_pages.len());
    let mut internal_pages = Vec::with_capacity(parsed_pages.len());
    let mut counts = PushCounts {
        total: parsed_pages.len(),
        ..PushCounts::default()
    };

    for (idx, page) in parsed_pages.into_iter().enumerate() {
        let (planned_parent, explicit_parent_id) =
            resolve_page_parent(&page, &options, &known_ids, &internal_pages);

        match known_ids[idx].clone() {
            None => {
                // Brand-new page.
                let media_warnings = check_unknown_media(
                    &adf_before_upload(&page),
                    BodyWrite::Create,
                    ConfluenceContentType::Page,
                    &page.title,
                    options.on_unknown_media(),
                )
                .with_context(|| format!("in {}", page.discovered.rel_path))?;
                warnings.extend(
                    media_warnings
                        .into_iter()
                        .map(|w| format!("{}: {w}", page.discovered.rel_path)),
                );

                // Validate preview ADF with placeholder file IDs.
                let mut preview_adf = materialize_adf(
                    &page,
                    &BTreeMap::new(),
                    "0",
                    instance_url,
                    &space_key,
                    &known_ids,
                );
                fill_missing_local_ids(&mut preview_adf);
                ValidatedAdfDocument::try_new_with_source(
                    preview_adf.clone(),
                    Some(&page.source_body),
                )
                .with_context(|| format!("in {}", page.discovered.rel_path))?;
                warnings.extend(
                    body_warnings(&preview_adf, LinkWrite::Create)
                        .into_iter()
                        .map(|w| format!("{}: {w}", page.discovered.rel_path)),
                );

                if let (Some(api), Some(sid)) = (api, space_id.as_deref()) {
                    if let Some(ref fm_parent) = explicit_parent_id {
                        if options.parent_id.is_none() {
                            api.check_parent("page", fm_parent, &space_key, sid)
                                .await
                                .with_context(|| format!("in {}", page.discovered.rel_path))?;
                        }
                    }
                    if page.status == PageStatus::Current {
                        if let Some(holder) = api.title_holder(sid, &page.title, None).await? {
                            if !pushed_id_set.contains(holder.id.as_str()) {
                                return Err(title_taken(&page.title, &space_key, &holder)
                                    .context(format!("in {}", page.discovered.rel_path)));
                            }
                        }
                    }
                }

                let upload_names: Vec<String> = page
                    .local_images
                    .iter()
                    .map(|i| i.filename.clone())
                    .collect();
                counts.created += 1;
                counts.attachments_uploaded += upload_names.len();

                let images = page
                    .local_images
                    .iter()
                    .cloned()
                    .map(|image| PlannedImage {
                        image,
                        plan: ImagePlan::Upload,
                    })
                    .collect();

                planned_pages.push(PlannedPage {
                    path: page.discovered.rel_path.clone(),
                    title: page.title.clone(),
                    status: page.status.as_str().to_string(),
                    parent: planned_parent,
                    action: PlannedPageAction::Create {
                        attachments_to_upload: upload_names,
                    },
                });
                internal_pages.push(InternalPage {
                    parsed: page,
                    existing_id: None,
                    explicit_parent_id,
                    base_version: None,
                    title_changed: false,
                    body_changed: true,
                    stored_body: None,
                    listed_comment_markers: None,
                    kept_markers: Vec::new(),
                    images,
                });
            }
            Some(page_id) => {
                let manifest_entry = loaded_manifest.get(&page_id);
                let media_warnings = check_unknown_media(
                    &adf_before_upload(&page),
                    BodyWrite::Document,
                    ConfluenceContentType::Page,
                    &page_id,
                    options.on_unknown_media(),
                )
                .with_context(|| format!("in {}", page.discovered.rel_path))?;

                if let (Some(api), Some(sid)) = (api, space_id.as_deref()) {
                    plan_connected_existing_page(
                        api,
                        sid,
                        &space_key,
                        instance_url,
                        &options,
                        page,
                        page_id,
                        manifest_entry,
                        planned_parent,
                        explicit_parent_id,
                        media_warnings,
                        &known_ids,
                        &pushed_id_set,
                        &mut warnings,
                        &mut counts,
                        &mut planned_pages,
                        &mut internal_pages,
                    )
                    .await?;
                } else {
                    plan_offline_existing_page(
                        &space_key,
                        instance_url,
                        page,
                        page_id,
                        manifest_entry,
                        planned_parent,
                        explicit_parent_id,
                        media_warnings,
                        &known_ids,
                        &mut warnings,
                        &mut counts,
                        &mut planned_pages,
                        &mut internal_pages,
                    )?;
                }
            }
        }
    }

    let manifest_path = options.input_dir.join(MANIFEST_FILE);
    Ok(PushPlan {
        input_dir: options.input_dir.clone(),
        manifest_path,
        space_key,
        space_id,
        warnings,
        pages: planned_pages,
        counts,
        internal: internal_pages,
        loaded_manifest,
        canonical_root,
        options,
    })
}

fn resolve_page_parent(
    page: &ParsedPage,
    options: &PushOptions,
    known_ids: &[Option<String>],
    internal_so_far: &[InternalPage],
) -> (PlannedParent, Option<String>) {
    if let Some(p_idx) = page.discovered.parent_idx {
        if let Some(existing_parent_id) = known_ids.get(p_idx).and_then(Clone::clone) {
            return (
                PlannedParent::Existing {
                    id: existing_parent_id.clone(),
                },
                Some(existing_parent_id),
            );
        }
        let parent_path = internal_so_far
            .get(p_idx)
            .map(|p| p.parsed.discovered.rel_path.clone())
            .unwrap_or_default();
        return (PlannedParent::NewPage { path: parent_path }, None);
    }
    if let Some(ref explicit) = options.parent_id {
        return (
            PlannedParent::Existing {
                id: explicit.clone(),
            },
            Some(explicit.clone()),
        );
    }
    if let Some(fm_parent) = page
        .frontmatter
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (
            PlannedParent::Existing {
                id: fm_parent.to_string(),
            },
            Some(fm_parent.to_string()),
        );
    }
    (PlannedParent::SpaceTop, None)
}

#[allow(clippy::too_many_arguments)]
async fn plan_connected_existing_page(
    api: &ConfluenceApi,
    space_id: &str,
    space_key: &str,
    instance_url: &str,
    options: &PushOptions,
    page: ParsedPage,
    page_id: String,
    manifest_entry: Option<&PushManifestEntry>,
    planned_parent: PlannedParent,
    explicit_parent_id: Option<String>,
    media_warnings: Vec<String>,
    known_ids: &[Option<String>],
    pushed_id_set: &BTreeSet<&str>,
    warnings: &mut Vec<String>,
    counts: &mut PushCounts,
    planned_pages: &mut Vec<PlannedPage>,
    internal_pages: &mut Vec<InternalPage>,
) -> Result<()> {
    let content_api = api
        .content(ConfluenceContentType::Page)
        .with_version_message(options.version_message.clone());
    let current = api
        .hint_content_type(
            content_api.get_content(&page_id).await,
            ConfluenceContentType::Page,
            &page_id,
            options.hints.content_type,
        )
        .await
        .with_context(|| format!("for {} (page {page_id})", page.discovered.rel_path))?;

    let (actual_space, current_version, remote_status_str, actual_parent, live_doc) =
        match &current.metadata {
            ContentMetadata::Confluence {
                space_key,
                version,
                status,
                parent_id,
                live_doc,
                ..
            } => (
                space_key.as_str(),
                *version,
                status.as_deref(),
                parent_id.as_deref(),
                *live_doc,
            ),
            ContentMetadata::Jira { .. } => ("", None, None, None, false),
        };

    let remote_status =
        PageStatus::of_content(ConfluenceContentType::Page, &page_id, remote_status_str)
            .with_context(|| format!("in {}", page.discovered.rel_path))?;
    if !actual_space.is_empty() && !actual_space.eq_ignore_ascii_case(space_key) {
        bail!(
            "{}: tracked page {page_id} is in space {actual_space}, not {space_key}; `push` \
             cannot move pages across spaces",
            page.discovered.rel_path
        );
    }
    if !page
        .frontmatter
        .status
        .as_deref()
        .map_or("", str::trim)
        .is_empty()
        && page.status != remote_status
    {
        bail!(
            "{}: frontmatter `status` is {}, but page {page_id} is {}; `push` does not change \
             an existing page's status",
            page.discovered.rel_path,
            page.status.as_str(),
            remote_status.as_str()
        );
    }

    // Warn when an existing page's remote parent differs from the tree's parent.
    let wanted_parent = match &planned_parent {
        PlannedParent::Existing { id } => Some(id.as_str()),
        PlannedParent::NewPage { .. } | PlannedParent::SpaceTop => None,
    };
    if let Some(wanted) = wanted_parent {
        if actual_parent != Some(wanted)
            && (page.discovered.parent_idx.is_some() || options.parent_id.is_some())
        {
            warnings.push(format!(
                "{}: page {page_id} has parent {} on Confluence, not {wanted}; `push` updates \
                 the page in place (use `confluence move` to reparent it)",
                page.discovered.rel_path,
                actual_parent.unwrap_or("none")
            ));
        }
    } else if let PlannedParent::NewPage { ref path } = planned_parent {
        warnings.push(format!(
            "{}: page {page_id} already exists on Confluence, so it is not moved under new \
             parent {path:?} (use `confluence move` after creation to reparent it)",
            page.discovered.rel_path
        ));
    }

    // Optimistic version / live-doc digest check. Warnings about overwriting
    // a newer version or live doc apply only when the page is actually updated.
    let mut version_warnings = Vec::new();
    check_existing_version(
        &page,
        &page_id,
        manifest_entry,
        &current,
        current_version,
        live_doc,
        options,
        &mut version_warnings,
    )?;

    // Plan attachments on `page_id` when local images are referenced.
    let (planned_images, file_ids, to_upload_names, to_update_names) =
        plan_existing_page_images(api, &page_id, &page.local_images, manifest_entry).await?;

    let mut preview_adf = materialize_adf(
        &page,
        &file_ids,
        &page_id,
        instance_url,
        space_key,
        known_ids,
    );
    fill_missing_local_ids(&mut preview_adf);
    // A comment added since the file was read keeps its highlight.
    let listed =
        listed_comment_markers(&page.frontmatter, &current, instance_url).map(<[String]>::to_vec);
    let mut kept =
        keep_added_highlights(&preview_adf, current.body_adf.as_ref(), listed.as_deref());
    if let Some(body) = kept.body.take() {
        preview_adf = body;
    }
    let kept_markers: Vec<String> = kept.kept.iter().map(|(id, _)| id.clone()).collect();
    // An `attachment:` reference the page holds already is written back.
    let validated = ValidatedAdfDocument::try_new_over(
        preview_adf.clone(),
        Some(&page.source_body),
        &AttachmentRefs::of_stored(current.body_adf.as_ref()),
    )
    .with_context(|| format!("in {}", page.discovered.rel_path))?;

    let has_new_link_target = page.md_links.iter().any(|l| {
        known_ids
            .get(l.target_idx)
            .and_then(Option::as_ref)
            .is_none()
    });
    let attachments_changed = !to_upload_names.is_empty() || !to_update_names.is_empty();
    let title_changed = page.title != current.title;
    let normalized_stored = current
        .body_adf
        .as_ref()
        .filter(|v| !v.is_null())
        .map(|stored| normalize_stored_for_push(stored, &preview_adf, instance_url));
    let same_stored = normalized_stored
        .as_ref()
        .is_some_and(|stored| same_body(&preview_adf, stored));
    let body_changed = has_new_link_target || attachments_changed || !same_stored;

    if !title_changed && !body_changed {
        counts.unchanged += 1;
        planned_pages.push(PlannedPage {
            path: page.discovered.rel_path.clone(),
            title: page.title.clone(),
            status: remote_status.as_str().to_string(),
            parent: planned_parent,
            action: PlannedPageAction::Unchanged {
                page_id: page_id.clone(),
                version: current_version,
            },
        });
        internal_pages.push(InternalPage {
            parsed: ParsedPage {
                status: remote_status,
                ..page
            },
            existing_id: Some(page_id),
            explicit_parent_id,
            base_version: current_version,
            title_changed: false,
            body_changed: false,
            stored_body: current.body_adf,
            listed_comment_markers: listed,
            kept_markers: Vec::new(),
            images: planned_images,
        });
        return Ok(());
    }

    warnings.extend(version_warnings);
    if let Some(draft_msg_warn) =
        draft_message_warning(options.version_message.as_deref(), &current)
    {
        warnings.push(format!("{}: {draft_msg_warn}", page.discovered.rel_path));
    }
    warnings.extend(
        media_warnings
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );
    warnings.extend(
        body_warnings(&preview_adf, LinkWrite::Update)
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );

    if title_changed && remote_status == PageStatus::Current {
        if let Some(holder) = api
            .title_holder(space_id, &page.title, Some(&page_id))
            .await?
        {
            if !pushed_id_set.contains(holder.id.as_str()) {
                return Err(title_taken(&page.title, space_key, &holder)
                    .context(format!("in {}", page.discovered.rel_path)));
            }
        }
    }

    warnings.extend(
        kept.note()
            .map(|note| format!("{}: {note}", page.discovered.rel_path)),
    );
    let anchor_warnings = check_write_anchors_after(
        &content_api,
        &page_id,
        &current,
        &validated,
        options.on_detach(),
        &kept.unkept,
    )
    .await
    .with_context(|| format!("in {}", page.discovered.rel_path))?;
    warnings.extend(
        anchor_warnings
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );

    let draft_warnings =
        check_write_draft(&content_api, &page_id, &current, options.on_editor_draft())
            .await
            .with_context(|| format!("in {}", page.discovered.rel_path))?;
    warnings.extend(
        draft_warnings
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );

    let diff = if body_changed {
        let before_doc: AdfDocument = normalized_stored
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_else(AdfDocument::new);
        let rendered = jfm_diff(&before_doc, &preview_adf)
            .with_context(|| format!("Failed to diff {}", page.discovered.rel_path))?;
        if rendered.is_empty() {
            Some("@@ ADF attributes/media updated @@\n".to_string())
        } else {
            Some(rendered)
        }
    } else {
        None
    };

    counts.updated += 1;
    counts.attachments_uploaded += to_upload_names.len();
    counts.attachments_updated += to_update_names.len();

    planned_pages.push(PlannedPage {
        path: page.discovered.rel_path.clone(),
        title: page.title.clone(),
        status: remote_status.as_str().to_string(),
        parent: planned_parent,
        action: PlannedPageAction::Update {
            page_id: page_id.clone(),
            base_version: current_version,
            title_from: title_changed.then(|| current.title.clone()),
            body_changed,
            diff,
            attachments_to_upload: to_upload_names,
            attachments_to_update: to_update_names,
        },
    });
    internal_pages.push(InternalPage {
        parsed: ParsedPage {
            status: remote_status,
            ..page
        },
        existing_id: Some(page_id),
        explicit_parent_id,
        base_version: current_version,
        title_changed,
        body_changed,
        stored_body: current.body_adf,
        listed_comment_markers: listed,
        kept_markers,
        images: planned_images,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_existing_version(
    page: &ParsedPage,
    page_id: &str,
    manifest_entry: Option<&PushManifestEntry>,
    current: &ContentItem,
    current_version: Option<u32>,
    live_doc: bool,
    options: &PushOptions,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let expected = manifest_entry
        .and_then(|e| e.version)
        .or(page.frontmatter.version);
    if let (Some(read_at), Some(actual)) = (expected, current_version) {
        if read_at != actual {
            if options.ignore_version {
                warnings.push(format!(
                    "{}: overwriting version {actual} of page {page_id} (last synced at version \
                     {read_at})",
                    page.discovered.rel_path
                ));
                return Ok(());
            }
            bail!(
                "{}: version conflict on page {page_id}: local sync is based on version \
                 {read_at}, but Confluence is at version {actual}. To overwrite version \
                 {actual} anyway, {}",
                page.discovered.rel_path,
                options.hints.ignore_version
            );
        }
    }
    if manifest_entry.and_then(|e| e.version).is_none() {
        if let Some(digest) = page
            .frontmatter
            .digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if digest != held_digest(Some(&current.title), current.body_adf.as_ref(), page_id) {
                if options.ignore_version {
                    warnings.push(format!(
                        "{}: overwriting live doc {page_id} whose content changed since read",
                        page.discovered.rel_path
                    ));
                } else {
                    bail!(
                        "{}: live doc {page_id} has changed on Confluence since it was read. \
                         To overwrite it anyway, {}",
                        page.discovered.rel_path,
                        options.hints.ignore_version
                    );
                }
            }
        } else if live_doc && page.frontmatter.version.is_some() {
            warnings.push(format!(
                "{}: page {page_id} is a live doc without a `digest`, so remote edits made \
                 without a version bump cannot be detected",
                page.discovered.rel_path
            ));
        }
    }
    Ok(())
}

async fn plan_existing_page_images(
    api: &ConfluenceApi,
    page_id: &str,
    local_images: &[LocalImage],
    manifest_entry: Option<&PushManifestEntry>,
) -> Result<(
    Vec<PlannedImage>,
    BTreeMap<String, String>,
    Vec<String>,
    Vec<String>,
)> {
    if local_images.is_empty() {
        return Ok((Vec::new(), BTreeMap::new(), Vec::new(), Vec::new()));
    }
    let remote = api
        .list_attachments_of(ConfluenceContentType::Page, page_id, None, 0)
        .await
        .with_context(|| format!("Failed to list attachments of page {page_id}"))?;
    let remote_by_lower: BTreeMap<String, &ConfluenceAttachment> = remote
        .results
        .iter()
        .map(|att| (att.title.to_lowercase(), att))
        .collect();

    let mut planned = Vec::with_capacity(local_images.len());
    let mut file_ids = BTreeMap::new();
    let mut to_upload = Vec::new();
    let mut to_update = Vec::new();

    for img in local_images {
        match remote_by_lower.get(&img.key_lower).copied() {
            None => {
                to_upload.push(img.filename.clone());
                file_ids.insert(img.key_lower.clone(), PREVIEW_FILE_ID.to_string());
                planned.push(PlannedImage {
                    image: img.clone(),
                    plan: ImagePlan::Upload,
                });
            }
            Some(remote_att) => {
                let recorded = manifest_entry.and_then(|e| e.attachments.get(&img.key_lower));
                let resolved_fid = remote_att
                    .file_id
                    .clone()
                    .or_else(|| recorded.and_then(|r| r.file_id.clone()));
                let is_unchanged = match (recorded, resolved_fid.as_ref()) {
                    (Some(rec), Some(_fid)) => rec.id == remote_att.id && rec.sha256 == img.sha256,
                    _ => false,
                };
                if is_unchanged {
                    let fid = resolved_fid.unwrap_or_else(|| PREVIEW_FILE_ID.to_string());
                    file_ids.insert(img.key_lower.clone(), fid.clone());
                    planned.push(PlannedImage {
                        image: img.clone(),
                        plan: ImagePlan::Unchanged {
                            attachment_id: remote_att.id.clone(),
                            file_id: fid,
                        },
                    });
                } else {
                    to_update.push(img.filename.clone());
                    file_ids.insert(
                        img.key_lower.clone(),
                        resolved_fid.unwrap_or_else(|| PREVIEW_FILE_ID.to_string()),
                    );
                    planned.push(PlannedImage {
                        image: img.clone(),
                        plan: ImagePlan::Update {
                            attachment_id: remote_att.id.clone(),
                        },
                    });
                }
            }
        }
    }

    Ok((planned, file_ids, to_upload, to_update))
}

#[allow(clippy::too_many_arguments)]
fn plan_offline_existing_page(
    space_key: &str,
    instance_url: &str,
    page: ParsedPage,
    page_id: String,
    manifest_entry: Option<&PushManifestEntry>,
    planned_parent: PlannedParent,
    explicit_parent_id: Option<String>,
    media_warnings: Vec<String>,
    known_ids: &[Option<String>],
    warnings: &mut Vec<String>,
    counts: &mut PushCounts,
    planned_pages: &mut Vec<PlannedPage>,
    internal_pages: &mut Vec<InternalPage>,
) -> Result<()> {
    warnings.extend(
        media_warnings
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );
    let mut preview_adf = materialize_adf(
        &page,
        &BTreeMap::new(),
        &page_id,
        instance_url,
        space_key,
        known_ids,
    );
    fill_missing_local_ids(&mut preview_adf);
    // The page is not read, so what it holds is not known: the push checks.
    let refs = AttachmentRefs::of_doc(&preview_adf);
    if let Err(unchecked) = refs.check(&AttachmentRefs::default()) {
        warnings.push(format!(
            "{}: {} not checked against the page, which was not read: the push refuses an \
             `attachment:` image the page does not hold already",
            page.discovered.rel_path,
            unchecked
                .urls
                .iter()
                .map(|url| format!("`{url}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    ValidatedAdfDocument::try_new_over(preview_adf.clone(), Some(&page.source_body), &refs)
        .with_context(|| format!("in {}", page.discovered.rel_path))?;
    warnings.extend(
        body_warnings(&preview_adf, LinkWrite::Update)
            .into_iter()
            .map(|w| format!("{}: {w}", page.discovered.rel_path)),
    );

    let mut upload_names = Vec::new();
    let mut update_names = Vec::new();
    let mut images = Vec::new();
    for img in &page.local_images {
        match manifest_entry.and_then(|e| e.attachments.get(&img.key_lower)) {
            None => {
                upload_names.push(img.filename.clone());
                images.push(PlannedImage {
                    image: img.clone(),
                    plan: ImagePlan::Upload,
                });
            }
            Some(rec) if rec.sha256 != img.sha256 => {
                update_names.push(img.filename.clone());
                images.push(PlannedImage {
                    image: img.clone(),
                    plan: ImagePlan::Update {
                        attachment_id: rec.id.clone(),
                    },
                });
            }
            Some(rec) => {
                images.push(PlannedImage {
                    image: img.clone(),
                    plan: ImagePlan::Unchanged {
                        attachment_id: rec.id.clone(),
                        file_id: rec
                            .file_id
                            .clone()
                            .unwrap_or_else(|| PREVIEW_FILE_ID.to_string()),
                    },
                });
            }
        }
    }

    counts.updated += 1;
    counts.attachments_uploaded += upload_names.len();
    counts.attachments_updated += update_names.len();

    let title_from = manifest_entry
        .map(|e| e.title.clone())
        .filter(|old| old != &page.title);

    planned_pages.push(PlannedPage {
        path: page.discovered.rel_path.clone(),
        title: page.title.clone(),
        status: page.status.as_str().to_string(),
        parent: planned_parent,
        action: PlannedPageAction::Update {
            page_id: page_id.clone(),
            base_version: manifest_entry.and_then(|e| e.version),
            title_from,
            body_changed: true,
            diff: None,
            attachments_to_upload: upload_names,
            attachments_to_update: update_names,
        },
    });
    internal_pages.push(InternalPage {
        parsed: page,
        existing_id: Some(page_id),
        explicit_parent_id,
        base_version: manifest_entry.and_then(|e| e.version),
        title_changed: true,
        body_changed: true,
        stored_body: None,
        listed_comment_markers: None,
        kept_markers: Vec::new(),
        images,
    });
    Ok(())
}

// ── Two-pass execution (`apply_push`) ───────────────────────────────────────

/// Executes a [`PushPlan`] against Confluence Cloud, saving `manifest.json`
/// after mutations (including when a later step fails or is cancelled).
///
/// Calls `on_event` after each page is created, updated or skipped so CLI
/// callers can stream progress lines as work completes.
pub async fn apply_push<F>(
    api: &ConfluenceApi,
    plan: PushPlan,
    mut on_event: F,
) -> Result<PushReport>
where
    F: FnMut(&AppliedPage),
{
    api.require_bodies("Pushing a local Markdown folder to Confluence")?;
    let Some(space_id) = plan.space_id.clone() else {
        bail!("Cannot apply an offline push plan without Confluence credentials");
    };
    let space_key = plan.space_key.clone();
    let instance_url = api.instance_url().to_string();
    let mut live_manifest = plan.loaded_manifest.clone();
    let mut mutated = false;

    let mut resolved_ids: Vec<Option<String>> = plan
        .internal
        .iter()
        .map(|p| p.existing_id.clone())
        .collect();
    let mut resolved_parents: Vec<Option<String>> = vec![None; plan.internal.len()];
    let mut deferred_new: BTreeSet<usize> = BTreeSet::new();
    // The version each create's answer named, to report.
    let mut created_versions: Vec<Option<u32>> = vec![None; plan.internal.len()];
    let mut created_ids: Vec<String> = Vec::new();
    let mut updated_ids: Vec<String> = Vec::new();
    let mut counts = PushCounts {
        total: plan.internal.len(),
        ..PushCounts::default()
    };

    // Pass 1: create new pages in parent-before-child order so every page in
    // the tree has a real `page_id`.
    for idx in 0..plan.internal.len() {
        let page = &plan.internal[idx];
        let parent_id = match page.parsed.discovered.parent_idx {
            Some(p_idx) => resolved_ids[p_idx].clone(),
            None => page.explicit_parent_id.clone(),
        };
        resolved_parents[idx].clone_from(&parent_id);

        if page.existing_id.is_some() {
            continue;
        }

        if interrupt::requested() {
            return Err(cancel_push(
                &plan.manifest_path,
                &plan.canonical_root,
                &live_manifest,
                mutated,
                &created_ids,
                &updated_ids,
            ));
        }

        let needs_pass2 = !page.images.is_empty()
            || page
                .parsed
                .md_links
                .iter()
                .any(|l| resolved_ids[l.target_idx].is_none());

        let create_adf = if needs_pass2 {
            initial_create_adf(&page.parsed, &instance_url, &space_key, &resolved_ids)
        } else {
            let mut doc = materialize_adf(
                &page.parsed,
                &BTreeMap::new(),
                "0",
                &instance_url,
                &space_key,
                &resolved_ids,
            );
            fill_missing_local_ids(&mut doc);
            doc
        };
        let validated = match ValidatedAdfDocument::try_new_with_source(
            create_adf,
            Some(&page.parsed.source_body),
        ) {
            Ok(v) => v,
            Err(err) => {
                return Err(stop_push(
                    anyhow::Error::from(err)
                        .context(format!("in {}", page.parsed.discovered.rel_path)),
                    &plan.canonical_root,
                    &live_manifest,
                    mutated,
                    &created_ids,
                    &updated_ids,
                ));
            }
        };

        let (new_id, created_version) = match api
            .post_new_content(
                ConfluenceContentType::Page,
                &space_key,
                &space_id,
                &page.parsed.title,
                &validated,
                parent_id.as_deref(),
                page.parsed.status,
                NewContentOptions::default(),
            )
            .await
        {
            Ok(created) => created,
            Err(err) => {
                return Err(stop_push(
                    err.context(format!("creating {}", page.parsed.discovered.rel_path)),
                    &plan.canonical_root,
                    &live_manifest,
                    mutated,
                    &created_ids,
                    &updated_ids,
                ));
            }
        };

        mutated = true;
        created_versions[idx] = created_version;
        resolved_ids[idx] = Some(new_id.clone());
        created_ids.push(new_id.clone());
        live_manifest.insert(
            new_id,
            PushManifestEntry {
                title: page.parsed.title.clone(),
                path: page.parsed.discovered.rel_path.clone(),
                parent_id,
                root: None,
                space_key: Some(space_key.clone()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );

        if needs_pass2 {
            deferred_new.insert(idx);
        }
    }

    // Pass 2: upload/update attachments, finalize deferred newly created pages,
    // update modified existing pages, and build per-page results in tree order.
    let mut results: Vec<AppliedPage> = Vec::with_capacity(plan.internal.len());
    let mut warnings = plan.warnings;

    for idx in 0..plan.internal.len() {
        let page = &plan.internal[idx];
        let Some(page_id) = resolved_ids[idx].clone() else {
            bail!(
                "Internal error: missing resolved page ID for {}",
                page.parsed.discovered.rel_path
            );
        };
        let is_new = page.existing_id.is_none();

        if is_new && !deferred_new.contains(&idx) {
            counts.created += 1;
            let applied = AppliedPage {
                path: page.parsed.discovered.rel_path.clone(),
                page_id,
                title: page.parsed.title.clone(),
                outcome: "created",
                version: created_versions[idx],
                attachments_uploaded: Vec::new(),
                attachments_updated: Vec::new(),
            };
            on_event(&applied);
            results.push(applied);
            continue;
        }

        if !is_new && !page.title_changed && !page.body_changed {
            // Unchanged existing page — ensure manifest entry has up-to-date metadata.
            let prev = live_manifest.get(&page_id).cloned();
            let mut att_map = prev
                .as_ref()
                .map(|e| e.attachments.clone())
                .unwrap_or_default();
            for img in &page.images {
                if let ImagePlan::Unchanged {
                    attachment_id,
                    file_id,
                } = &img.plan
                {
                    att_map.insert(
                        img.image.key_lower.clone(),
                        ManifestAttachment {
                            id: attachment_id.clone(),
                            file_id: Some(file_id.clone()),
                            sha256: img.image.sha256.clone(),
                        },
                    );
                }
            }
            live_manifest.insert(
                page_id.clone(),
                PushManifestEntry {
                    title: page.parsed.title.clone(),
                    path: page.parsed.discovered.rel_path.clone(),
                    parent_id: prev
                        .as_ref()
                        .and_then(|e| e.parent_id.clone())
                        .or_else(|| resolved_parents[idx].clone()),
                    root: prev.and_then(|e| e.root),
                    space_key: Some(space_key.clone()),
                    version: page.base_version,
                    attachments: att_map,
                },
            );
            counts.unchanged += 1;
            let applied = AppliedPage {
                path: page.parsed.discovered.rel_path.clone(),
                page_id,
                title: page.parsed.title.clone(),
                outcome: "unchanged",
                version: page.base_version,
                attachments_uploaded: Vec::new(),
                attachments_updated: Vec::new(),
            };
            on_event(&applied);
            results.push(applied);
            continue;
        }

        // Upload or update attachments for `page_id` first so their `fileId`s
        // can be written into the body.
        let mut file_ids: BTreeMap<String, String> = BTreeMap::new();
        let mut att_manifest: BTreeMap<String, ManifestAttachment> = live_manifest
            .get(&page_id)
            .map(|e| e.attachments.clone())
            .unwrap_or_default();
        let mut uploaded_names = Vec::new();
        let mut updated_att_names = Vec::new();

        for img in &page.images {
            match &img.plan {
                ImagePlan::Unchanged {
                    attachment_id,
                    file_id,
                } => {
                    file_ids.insert(img.image.key_lower.clone(), file_id.clone());
                    att_manifest.insert(
                        img.image.key_lower.clone(),
                        ManifestAttachment {
                            id: attachment_id.clone(),
                            file_id: Some(file_id.clone()),
                            sha256: img.image.sha256.clone(),
                        },
                    );
                }
                ImagePlan::Upload | ImagePlan::Update { .. } => {
                    if interrupt::requested() {
                        return Err(cancel_push(
                            &plan.manifest_path,
                            &plan.canonical_root,
                            &live_manifest,
                            mutated,
                            &created_ids,
                            &updated_ids,
                        ));
                    }
                    // A file that is no longer what was checked fails here,
                    // before anything of it is sent.
                    let att_res = match (&img.plan, read_planned_image(&img.image)) {
                        (_, Err(err)) => Err(err),
                        (ImagePlan::Upload, Ok(file)) => {
                            api.upload_checked_attachment(
                                &page_id,
                                &file,
                                Some(&img.image.filename),
                                None,
                                false,
                            )
                            .await
                        }
                        (ImagePlan::Update { attachment_id }, Ok(file)) => {
                            api.update_checked_attachment(
                                &page_id,
                                attachment_id,
                                &file,
                                None,
                                None,
                                false,
                            )
                            .await
                        }
                        (ImagePlan::Unchanged { .. }, _) => unreachable!(),
                    };
                    let att = match att_res {
                        Ok(att) => att,
                        Err(err) => {
                            return Err(stop_push(
                                err.context(format!(
                                    "uploading attachment {:?} to page {page_id} ({})",
                                    img.image.filename, page.parsed.discovered.rel_path
                                )),
                                &plan.canonical_root,
                                &live_manifest,
                                mutated,
                                &created_ids,
                                &updated_ids,
                            ));
                        }
                    };
                    mutated = true;
                    let resolved_fid = match att.file_id {
                        Some(fid) if !fid.is_empty() => fid,
                        _ => lookup_file_id(api, &page_id, &att.id)
                            .await
                            .unwrap_or_else(|| att.id.clone()),
                    };
                    file_ids.insert(img.image.key_lower.clone(), resolved_fid.clone());
                    att_manifest.insert(
                        img.image.key_lower.clone(),
                        ManifestAttachment {
                            id: att.id,
                            file_id: Some(resolved_fid),
                            sha256: img.image.sha256.clone(),
                        },
                    );
                    if let Some(entry) = live_manifest.get_mut(&page_id) {
                        entry.attachments = att_manifest.clone();
                    }
                    if matches!(img.plan, ImagePlan::Upload) {
                        uploaded_names.push(img.image.filename.clone());
                        counts.attachments_uploaded += 1;
                    } else {
                        updated_att_names.push(img.image.filename.clone());
                        counts.attachments_updated += 1;
                    }
                }
            }
        }

        if interrupt::requested() {
            return Err(cancel_push(
                &plan.manifest_path,
                &plan.canonical_root,
                &live_manifest,
                mutated,
                &created_ids,
                &updated_ids,
            ));
        }

        let mut final_adf = materialize_adf(
            &page.parsed,
            &file_ids,
            &page_id,
            &instance_url,
            &space_key,
            &resolved_ids,
        );
        fill_missing_local_ids(&mut final_adf);
        // As planned: the body keeps the highlights added since the file was
        // read. The plan has said so.
        if let Some(body) = keep_added_highlights(
            &final_adf,
            page.stored_body.as_ref(),
            page.listed_comment_markers.as_deref(),
        )
        .body
        {
            final_adf = body;
        }
        // The body is made again here, with the uploads' IDs: it has to hold
        // what the plan said it would.
        let placed = annotation_ids(&final_adf);
        if let Some(missing) = page.kept_markers.iter().find(|id| !placed.contains(id)) {
            return Err(stop_push(
                anyhow::anyhow!(
                    "{}: the highlight of annotation {missing}, added since the file was read, \
                     could not be put back on page {page_id} as planned, so the page was not \
                     updated",
                    page.parsed.discovered.rel_path
                ),
                &plan.canonical_root,
                &live_manifest,
                mutated,
                &created_ids,
                &updated_ids,
            ));
        }
        let validated = match ValidatedAdfDocument::try_new_over(
            final_adf.clone(),
            Some(&page.parsed.source_body),
            &AttachmentRefs::of_stored(page.stored_body.as_ref()),
        ) {
            Ok(v) => v,
            Err(err) => {
                return Err(stop_push(
                    anyhow::Error::from(err)
                        .context(format!("in {}", page.parsed.discovered.rel_path)),
                    &plan.canonical_root,
                    &live_manifest,
                    mutated,
                    &created_ids,
                    &updated_ids,
                ));
            }
        };

        // If an existing page's attachment binary was updated under the same
        // `fileId` and neither the title nor the materialized ADF changed, no
        // page body PUT is needed — the attachment version bump is already live!
        let skip_body_put = !is_new
            && !page.title_changed
            && page
                .stored_body
                .as_ref()
                .filter(|v| !v.is_null())
                .is_some_and(|stored| {
                    let normalized = normalize_stored_for_push(stored, &final_adf, &instance_url);
                    same_body(&final_adf, &normalized)
                });

        // What the manifest records, and what is reported: only the latter
        // has to be a version Confluence named.
        let (final_version, reported_version) = if skip_body_put {
            // The page's body was not written, so it is where it was. No
            // version is given for an updated draft.
            let reported = page
                .base_version
                .filter(|_| page.parsed.status != PageStatus::Draft);
            (page.base_version, reported)
        } else {
            let msg = if is_new {
                None
            } else {
                plan.options.version_message.clone()
            };
            let content_api = api
                .content(ConfluenceContentType::Page)
                .with_version_message(msg);
            let base_version = if is_new { Some(1) } else { page.base_version };
            let title_arg = (!is_new && page.title_changed).then_some(page.parsed.title.as_str());
            let outcome = match content_api
                .update_content(&page_id, &validated, title_arg, base_version)
                .await
            {
                Ok(outcome) => outcome,
                Err(err) => {
                    return Err(stop_push(
                        err.context(format!(
                            "updating page {page_id} ({})",
                            page.parsed.discovered.rel_path
                        )),
                        &plan.canonical_root,
                        &live_manifest,
                        mutated,
                        &created_ids,
                        &updated_ids,
                    ));
                }
            };
            mutated = true;
            let kept = outcome.kept();
            if let (false, Some(v)) = (is_new, kept) {
                warnings.push(format!(
                    "{}: Confluence accepted the update of page {page_id} without creating a new \
                     version (still at version {v})",
                    page.parsed.discovered.rel_path
                ));
            }
            let reported = match outcome {
                UpdateOutcome::NewVersion(v) | UpdateOutcome::KeptVersion(v) => Some(v),
                // A new draft is still at the version its create named.
                UpdateOutcome::Unreported if page.parsed.status == PageStatus::Draft => {
                    created_versions[idx]
                }
                UpdateOutcome::Unreported => None,
            };
            let recorded =
                kept.or_else(|| base_version.map(|v| page.parsed.status.next_version(v)));
            (recorded, reported)
        };

        let prev = live_manifest.get(&page_id).cloned();
        live_manifest.insert(
            page_id.clone(),
            PushManifestEntry {
                title: page.parsed.title.clone(),
                path: page.parsed.discovered.rel_path.clone(),
                parent_id: prev
                    .as_ref()
                    .and_then(|e| e.parent_id.clone())
                    .or_else(|| resolved_parents[idx].clone()),
                root: prev.and_then(|e| e.root),
                space_key: Some(space_key.clone()),
                version: final_version,
                attachments: att_manifest,
            },
        );

        let outcome = if is_new {
            counts.created += 1;
            "created"
        } else {
            counts.updated += 1;
            updated_ids.push(page_id.clone());
            "updated"
        };
        let applied = AppliedPage {
            path: page.parsed.discovered.rel_path.clone(),
            page_id,
            title: page.parsed.title.clone(),
            outcome,
            version: reported_version,
            attachments_uploaded: uploaded_names,
            attachments_updated: updated_att_names,
        };
        on_event(&applied);
        results.push(applied);
    }

    if mutated || !plan.manifest_path.exists() || live_manifest != plan.loaded_manifest {
        if let Err(not_saved) = write_pushed_manifest(&plan.canonical_root, &live_manifest) {
            return Err(if mutated {
                not_saved.context(unrecorded(&created_ids, &updated_ids))
            } else {
                not_saved
            });
        }
    }

    Ok(PushReport {
        space_key,
        space_id,
        input_dir: plan.input_dir.display().to_string(),
        manifest_path: plan.manifest_path.display().to_string(),
        counts,
        created_ids,
        updated_ids,
        pages: results,
        warnings,
    })
}

async fn lookup_file_id(api: &ConfluenceApi, page_id: &str, attachment_id: &str) -> Option<String> {
    let page = api
        .list_attachments_of(ConfluenceContentType::Page, page_id, None, 0)
        .await
        .ok()?;
    page.results
        .into_iter()
        .find(|a| a.id == attachment_id)
        .and_then(|a| a.file_id)
        .filter(|fid| !fid.is_empty())
}

/// `error`, which ends a push part way, once the manifest is saved if anything
/// was written to Confluence. When it cannot be saved, the error says so.
fn stop_push(
    error: anyhow::Error,
    canonical_root: &Path,
    manifest: &BTreeMap<String, PushManifestEntry>,
    mutated: bool,
    created_ids: &[String],
    updated_ids: &[String],
) -> anyhow::Error {
    if mutated {
        if let Err(not_saved) = write_pushed_manifest(canonical_root, manifest) {
            let unrecorded = unrecorded(created_ids, updated_ids);
            return error.context(format!("{unrecorded} ({not_saved:#})"));
        }
    }
    error
}

/// The error for a push that is cancelled, once the manifest is saved if
/// anything was written to Confluence.
fn cancel_push(
    manifest_path: &Path,
    canonical_root: &Path,
    manifest: &BTreeMap<String, PushManifestEntry>,
    mutated: bool,
    created_ids: &[String],
    updated_ids: &[String],
) -> anyhow::Error {
    let not_saved = if mutated {
        write_pushed_manifest(canonical_root, manifest).err()
    } else {
        None
    };
    Cancelled(cancelled_summary(
        manifest_path,
        created_ids,
        updated_ids,
        mutated,
        not_saved.as_ref(),
    ))
    .into()
}

fn listed(ids: &[String]) -> String {
    if ids.is_empty() {
        "none".to_string()
    } else {
        ids.join(", ")
    }
}

/// What is said of a push whose manifest could not be saved.
fn unrecorded(created_ids: &[String], updated_ids: &[String]) -> String {
    format!(
        "{MANIFEST_FILE} was not written, so what this push wrote on Confluence is not recorded. \
         Created: {}. Updated: {}",
        listed(created_ids),
        listed(updated_ids)
    )
}

fn cancelled_summary(
    manifest_path: &Path,
    created_ids: &[String],
    updated_ids: &[String],
    mutated: bool,
    not_saved: Option<&anyhow::Error>,
) -> String {
    if created_ids.is_empty() && updated_ids.is_empty() && !mutated {
        return crate::atlassian::interrupt::NOTHING_SUBMITTED.to_string();
    }
    if let Some(not_saved) = not_saved {
        let unrecorded = unrecorded(created_ids, updated_ids);
        return format!("Push cancelled. {unrecorded} ({not_saved:#})");
    }
    format!(
        "Push cancelled. Created: {}. Updated: {}. {} records the completed changes",
        listed(created_ids),
        listed(updated_ids),
        manifest_path.display()
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::{AtlassianAuth, AtlassianCredentials};
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::interrupt::test_support::cancelled;
    use crate::atlassian::media_embed::{embed_images, EmbedOptions, JiraAttachmentStore};

    /// The digest of the fixture file at `path`, as the manifest records it.
    fn sha256_file(path: &Path) -> Result<String> {
        Ok(content_sha256(&fs::read(path)?))
    }

    /// Minimal valid 1x1 PNG binary for attachment upload tests.
    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];

    fn default_options(dir: &Path) -> PushOptions {
        PushOptions {
            input_dir: dir.to_path_buf(),
            space_key: Some("ENG".to_string()),
            parent_id: None,
            title_prefix: None,
            version_message: None,
            ignore_version: false,
            detach_comments: false,
            overwrite_editor_draft: false,
            unlink_media: false,
            hints: PUSH_CLI,
        }
    }

    #[tokio::test]
    async fn push_keeps_a_highlight_added_since_the_file_was_read() {
        // rust-works/jiraiya#1016
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let text = json!({"type": "text", "text": "The highlighted phrase, in a line long enough to be its own"});
        let mut marked = text.clone();
        marked["marks"] = json!([{"type": "annotation",
            "attrs": {"id": "marker-1", "annotationType": "inlineComment"}}]);
        let body = json!({"version": 1, "type": "doc",
            "content": [{"type": "paragraph", "content": [marked]}]});
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/600"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "600", "title": "Page", "status": "current", "spaceId": "100",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/600"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "600", "version": {"number": 4}
            })))
            .mount(&server)
            .await;
        let api = test_api(&server);
        let file = |more: &str| {
            format!(
                "---\ntype: confluence\npage_id: '600'\ntitle: Page\nversion: 3\n\
                 comment_markers: []\n---\n\nThe highlighted phrase, in a line long enough to be its own\n{more}"
            )
        };

        // The span alone is nothing to push.
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", file(""));
        let entry = PushManifestEntry {
            title: "Page".to_string(),
            path: "index.md".to_string(),
            parent_id: None,
            root: None,
            space_key: Some("ENG".to_string()),
            version: Some(3),
            attachments: BTreeMap::new(),
        };
        write_manifest(dir.path(), &BTreeMap::from([("600".to_string(), entry)])).unwrap();
        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        apply_push(&api, plan, |_| {}).await.unwrap();
        assert!(crate::test_support::put_bodies(&server).await.is_empty());

        // A new title sends the body, which keeps the highlight.
        let renamed = file("").replace("title: Page", "title: Renamed");
        write_file_in(dir.path(), "index.md", renamed);
        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert!(
            format!("{plan:?}").contains("keeping 1 inline-comment highlight"),
            "{plan:?}"
        );
        // An apply that cannot place what the plan did fails the page.
        let mut spoiled = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        spoiled.internal[0].stored_body = Some(json!({"version": 1, "type": "doc",
            "content": [{"type": "paragraph", "content": [
                {"type": "text", "text": "Other", "marks": marked["marks"]}]}]}));
        let err = apply_push(&api, spoiled, |_| {}).await.unwrap_err();
        assert!(format!("{err:#}").contains("as planned"), "{err:#}");
        assert!(crate::test_support::put_bodies(&server).await.is_empty());

        apply_push(&api, plan, |_| {}).await.unwrap();
        let puts = crate::test_support::put_bodies(&server).await;
        assert_eq!(puts.len(), 1);
        assert!(puts[0].to_string().contains("marker-1"), "{}", puts[0]);
    }

    fn test_api(server: &MockServer) -> ConfluenceApi {
        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    fn write_file_in(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    async fn mount_space(server: &MockServer, space_key: &str, space_id: &str) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", space_key))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": space_id,
                    "key": space_key,
                    "name": space_key,
                    "type": "global",
                    "status": "current"
                }]
            })))
            .mount(server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/spaces/{space_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": space_id,
                "key": space_key,
                "name": space_key
            })))
            .mount(server)
            .await;
    }

    async fn mount_free_titles(server: &MockServer, space_id: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/spaces/{space_id}/pages")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(server)
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn mount_existing_page(
        server: &MockServer,
        page_id: &str,
        space_id: &str,
        title: &str,
        status: &str,
        version: u32,
        parent_id: Option<&str>,
        adf_body: Value,
    ) {
        let mut body_json = json!({
            "id": page_id,
            "title": title,
            "status": status,
            "spaceId": space_id,
            "version": { "number": version },
            "body": {
                "atlas_doc_format": {
                    "value": serde_json::to_string(&adf_body).unwrap()
                }
            }
        });
        if let Some(pid) = parent_id {
            body_json["parentId"] = json!(pid);
        }
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/pages/{page_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body_json))
            .mount(server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/api/v2/pages/{page_id}/inline-comments"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(server)
            .await;
    }

    struct SequentialPageCreator {
        counter: Arc<AtomicUsize>,
        space_id: String,
    }

    impl Respond for SequentialPageCreator {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            ResponseTemplate::new(200).set_body_json(json!({
                "id": format!("100{n}"),
                "title": body.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
                "status": body.get("status").and_then(Value::as_str).unwrap_or("current"),
                "spaceId": self.space_id,
                "version": { "number": 1 }
            }))
        }
    }

    /// A report gives only the versions Confluence named
    /// (rust-works/jiraiya#1010), while the manifest still records the one the
    /// write was sent as.
    #[tokio::test]
    async fn push_reports_only_the_versions_confluence_named() {
        for (status, answer, reported) in [
            ("current", json!({"version": {"number": 4}}), Some(4)),
            ("current", json!({"version": {"number": 3}}), Some(3)),
            ("current", json!({}), None),
            ("draft", json!({"version": {"number": 1}}), None),
        ] {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            let version = if status == "draft" { 1 } else { 3 };
            let stored = markdown_to_adf("Old.\n").unwrap();
            mount_existing_page(
                &server,
                "700",
                "100",
                "Page",
                status,
                version,
                None,
                serde_json::to_value(&stored).unwrap(),
            )
            .await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/pages/700"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(
                dir.path(),
                "index.md",
                format!(
                    "---\ntype: confluence\npage_id: '700'\ntitle: Page\nspace_key: ENG\n\
                     status: {status}\nversion: {version}\n---\nNew.\n"
                ),
            );
            write_manifest(
                dir.path(),
                &BTreeMap::from([(
                    "700".to_string(),
                    PushManifestEntry {
                        title: "Page".to_string(),
                        path: "index.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(version),
                        attachments: BTreeMap::new(),
                    },
                )]),
            )
            .unwrap();
            let api = test_api(&server);
            let mut options = default_options(dir.path());
            options.overwrite_editor_draft = true;
            let plan = plan_push(Some(&api), options).await.unwrap();
            let report = apply_push(&api, plan, |_| {}).await.unwrap();

            assert_eq!(report.pages[0].outcome, "updated");
            assert_eq!(report.pages[0].version, reported, "{status} {answer}");
            let recorded = if status == "draft" {
                1
            } else if reported == Some(3) {
                3
            } else {
                4
            };
            assert_eq!(
                read_manifest(dir.path()).unwrap()["700"].version,
                Some(recorded)
            );
        }
    }

    /// A created page is at the version its create's answer named, if any.
    #[tokio::test]
    async fn push_reports_a_created_pages_version_only_when_answered() {
        for (answer, reported) in [
            (json!({"id": "800", "version": {"number": 1}}), Some(1)),
            (json!({"id": "800"}), None),
            (json!({"id": "800", "version": "odd"}), None),
        ] {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/pages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(dir.path(), "index.md", "# Page\n\nNew.\n");
            let api = test_api(&server);
            let plan = plan_push(Some(&api), default_options(dir.path()))
                .await
                .unwrap();
            let report = apply_push(&api, plan, |_| {}).await.unwrap();

            assert_eq!(report.pages[0].outcome, "created");
            assert_eq!(report.pages[0].version, reported, "{answer}");
            assert_eq!(read_manifest(dir.path()).unwrap()["800"].version, Some(1));
        }
    }

    // ── Manifest I/O & portable paths ────────────────────────────────────────

    #[test]
    fn manifest_roundtrip_normalizes_paths_and_preserves_download_root() {
        assert_eq!(portable_path(r"sub\nested\index.md"), "sub/nested/index.md");

        let dir = TempDir::new().unwrap();
        assert!(read_manifest(dir.path()).unwrap().is_empty());

        fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{
                "101": {
                    "title": "Root",
                    "path": "sub\\index.md",
                    "parent_id": "50",
                    "root": {"id": "101", "content_type": "page"},
                    "space_key": "ENG",
                    "version": 3,
                    "attachments": {
                        "Diagram.PNG": {
                            "id": "att1",
                            "file_id": "11111111-1111-1111-1111-111111111111",
                            "sha256": "sha256:abcd"
                        }
                    }
                }
            }"#,
        )
        .unwrap();

        let loaded = read_manifest(dir.path()).unwrap();
        let entry = &loaded["101"];
        assert_eq!(entry.path, "sub/index.md");
        assert_eq!(entry.version, Some(3));
        assert!(entry.attachments.contains_key("diagram.png"));
        assert_eq!(
            entry.root,
            Some(json!({"id": "101", "content_type": "page"}))
        );

        write_manifest(dir.path(), &loaded).unwrap();
        let reloaded = read_manifest(dir.path()).unwrap();
        assert_eq!(reloaded, loaded);
    }

    #[test]
    fn manifest_rejects_malformed_json_and_duplicate_paths() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(MANIFEST_FILE), "{not valid json").unwrap();
        let err = read_manifest(dir.path()).unwrap_err();
        assert!(err.to_string().contains("Failed to parse"), "{err:#}");

        fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{
                "1": {"title": "A", "path": "same.md"},
                "2": {"title": "B", "path": "same.md"}
            }"#,
        )
        .unwrap();
        let err = read_manifest(dir.path()).unwrap_err();
        assert!(
            err.to_string().contains("maps both page 1 and page 2"),
            "{err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_refuses_symlinks_on_read_and_write() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let target = outside.path().join("real.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, dir.path().join(MANIFEST_FILE)).unwrap();

        let err = read_manifest(dir.path()).unwrap_err();
        assert!(err.to_string().contains("symbolic links"), "{err:#}");

        let err = write_manifest(dir.path(), &BTreeMap::new()).unwrap_err();
        assert!(err.to_string().contains("symbolic links"), "{err:#}");
    }

    // ── Tree discovery & validation ──────────────────────────────────────────

    #[tokio::test]
    async fn tree_discovery_orders_parents_before_children_and_ignores_metadata() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# Handbook\n\nRoot.");
        write_file_in(dir.path(), "alpha.md", "# Alpha\n\nLeaf.");
        write_file_in(dir.path(), "paired.md", "# Paired\n\nSection.");
        write_file_in(dir.path(), "paired/child.md", "# Paired Child\n\nLeaf.");
        write_file_in(dir.path(), "sub/index.md", "# Sub\n\nContainer.");
        write_file_in(dir.path(), "sub/deep.md", "# Deep\n\nNested.");
        // Ignored entries:
        write_file_in(dir.path(), "attachments/ignored.md", "# Ignored");
        write_file_in(dir.path(), ".hidden/secret.md", "# Secret");
        write_file_in(dir.path(), ".draft.md", "# Hidden File");
        write_file_in(dir.path(), "assets/diagram.png", TINY_PNG);
        write_file_in(dir.path(), "meta.json", "{}");
        write_file_in(dir.path(), "download.log", "ok");

        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        let paths_and_parents: Vec<(&str, &PlannedParent)> = plan
            .pages
            .iter()
            .map(|p| (p.path.as_str(), &p.parent))
            .collect();
        assert_eq!(
            paths_and_parents,
            vec![
                ("index.md", &PlannedParent::SpaceTop),
                (
                    "alpha.md",
                    &PlannedParent::NewPage {
                        path: "index.md".to_string()
                    }
                ),
                (
                    "paired.md",
                    &PlannedParent::NewPage {
                        path: "index.md".to_string()
                    }
                ),
                (
                    "paired/child.md",
                    &PlannedParent::NewPage {
                        path: "paired.md".to_string()
                    }
                ),
                (
                    "sub/index.md",
                    &PlannedParent::NewPage {
                        path: "index.md".to_string()
                    }
                ),
                (
                    "sub/deep.md",
                    &PlannedParent::NewPage {
                        path: "sub/index.md".to_string()
                    }
                ),
            ]
        );
    }

    #[tokio::test]
    async fn tree_discovery_supports_multi_root_and_rejects_ambiguous_or_orphan_dirs() {
        // Multi-root directory (no root index.md, like `confluence download --space`):
        let multi = TempDir::new().unwrap();
        write_file_in(multi.path(), "first.md", "# First");
        write_file_in(multi.path(), "second/index.md", "# Second");
        let mut opts = default_options(multi.path());
        opts.parent_id = Some("777".to_string());
        let plan = plan_push(None, opts).await.unwrap();
        assert_eq!(plan.pages.len(), 2);
        assert_eq!(
            plan.pages[0].parent,
            PlannedParent::Existing {
                id: "777".to_string()
            }
        );
        assert_eq!(
            plan.pages[1].parent,
            PlannedParent::Existing {
                id: "777".to_string()
            }
        );

        // Ambiguous container: both `sub.md` and `sub/index.md`:
        let ambig = TempDir::new().unwrap();
        write_file_in(ambig.path(), "sub.md", "# Sub A");
        write_file_in(ambig.path(), "sub/index.md", "# Sub B");
        let err = plan_push(None, default_options(ambig.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Ambiguous container page"),
            "{err:#}"
        );

        // Unparented subdirectory with `.md` inside:
        let orphan = TempDir::new().unwrap();
        write_file_in(orphan.path(), "index.md", "# Root");
        write_file_in(orphan.path(), "orphan/leaf.md", "# Leaf");
        let err = plan_push(None, default_options(orphan.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("contains Markdown files without a container page"),
            "{err:#}"
        );

        // Empty directory:
        let empty = TempDir::new().unwrap();
        let err = plan_push(None, default_options(empty.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("No Markdown (.md) files found"),
            "{err:#}"
        );

        // Non-directory path:
        let file_path = orphan.path().join("index.md");
        let err = plan_push(None, default_options(&file_path))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_and_escaping_paths_are_refused() {
        use std::os::unix::fs::symlink;

        let outside = TempDir::new().unwrap();
        write_file_in(outside.path(), "secret.md", "# Secret");
        write_file_in(outside.path(), "secret.png", TINY_PNG);

        // Symlinked `.md` file:
        let sym_md = TempDir::new().unwrap();
        symlink(
            outside.path().join("secret.md"),
            sym_md.path().join("index.md"),
        )
        .unwrap();
        let err = plan_push(None, default_options(sym_md.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err:#}");

        // Symlinked `sub/index.md`:
        let sym_sub = TempDir::new().unwrap();
        write_file_in(sym_sub.path(), "index.md", "# Root");
        write_file_in(sym_sub.path(), "sub/leaf.md", "# Leaf");
        symlink(
            outside.path().join("secret.md"),
            sym_sub.path().join("sub/index.md"),
        )
        .unwrap();
        let err = plan_push(None, default_options(sym_sub.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err:#}");

        // Symlinked local image:
        let sym_img = TempDir::new().unwrap();
        symlink(
            outside.path().join("secret.png"),
            sym_img.path().join("pic.png"),
        )
        .unwrap();
        write_file_in(sym_img.path(), "index.md", "# Root\n\n![alt](pic.png)\n");
        let err = plan_push(None, default_options(sym_img.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err:#}");

        // Image escaping `input_dir` via `..`:
        let parent_box = TempDir::new().unwrap();
        write_file_in(parent_box.path(), "outside.png", TINY_PNG);
        let nested = parent_box.path().join("docs");
        write_file_in(&nested, "index.md", "# Docs\n\n![alt](../outside.png)\n");
        let err = plan_push(None, default_options(&nested)).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("resolves outside the pushed directory"),
            "{err:#}"
        );

        // Relative `.md` link escaping `input_dir` via `..`:
        let link_escape = parent_box.path().join("docs2");
        write_file_in(
            &link_escape,
            "index.md",
            "# Docs\n\nSee [Out](../outside.md).\n",
        );
        let err = plan_push(None, default_options(&link_escape))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("resolves outside the pushed directory"),
            "{err:#}"
        );
    }

    // ── What was walked is what is read ─────────────────────────────────────

    /// Replaces the directory at `link` with a link to the one at `target`: a
    /// junction on Windows, which needs no privilege to make.
    fn put_directory_link(target: &Path, link: &Path) {
        fs::rename(link, link.with_extension("moved")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            // `mklink` takes no `\\?\` path.
            let made = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &display_path(link),
                    &display_path(target),
                ])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    /// Walks `pushed`, changes the files with `change`, then reads the pages
    /// the walk found, and returns the error. `outside` mirrors `pushed`, with
    /// a secret in every page.
    fn refused_after_the_walk(change: impl Fn(&Path)) -> String {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for (tree, body) in [("pushed", "Body."), ("outside", "SECRET")] {
            for page in ["index.md", "sub/index.md", "sub/leaf.md"] {
                let title = format!("# {page}\n\n{body}\n");
                write_file_in(&root, &format!("{tree}/{page}"), title);
            }
        }
        let pushed = root.join("pushed");
        let discovered = discover_tree(&pushed, &pushed).unwrap();
        change(&root);
        let read = parse_all_pages(discovered, &pushed, &default_options(&pushed));
        format!("{:#}", read.expect_err("the pages were read"))
    }

    fn assert_changed_after_the_walk(err: &str) {
        assert!(err.contains("changed after it was checked"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn push_does_not_follow_a_link_put_in_place_of_a_page_after_the_walk() {
        for page in ["index.md", "sub/index.md", "sub/leaf.md"] {
            let err = refused_after_the_walk(|root| {
                let link = root.join("pushed").join(page);
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(root.join("outside").join(page), link).unwrap();
            });
            assert_changed_after_the_walk(&err);
        }
    }

    #[test]
    fn push_does_not_follow_a_link_put_in_place_of_a_page_directory_after_the_walk() {
        let err = refused_after_the_walk(|root| {
            put_directory_link(&root.join("outside/sub"), &root.join("pushed/sub"));
        });
        assert_changed_after_the_walk(&err);
    }

    #[test]
    fn push_reads_no_page_once_the_pushed_directory_is_replaced_by_a_link() {
        let err = refused_after_the_walk(|root| {
            put_directory_link(&root.join("outside"), &root.join("pushed"));
        });
        assert_changed_after_the_walk(&err);
    }

    #[test]
    fn push_reads_no_manifest_once_the_pushed_directory_is_replaced_by_a_link() {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        write_file_in(&root, "pushed/manifest.json", "{}");
        write_file_in(&root, "outside/manifest.json", "SECRET");
        let pushed = root.join("pushed");
        put_directory_link(&root.join("outside"), &pushed);

        let err = format!("{:#}", read_manifest_in(&pushed, &pushed).unwrap_err());

        assert_changed_after_the_walk(&err);
    }

    #[test]
    fn a_manifest_in_a_directory_that_is_not_there_is_empty() {
        let dir = TempDir::new().unwrap();
        assert!(read_manifest(&dir.path().join("none")).unwrap().is_empty());
    }

    /// Windows and macOS find these names whatever their case, and reading a
    /// file where the walk found it must still do so.
    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn push_reads_files_whose_names_differ_in_case() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "Index.md", "# Root\n");
        write_file_in(dir.path(), "sub/Index.md", "# Sub\n");
        write_file_in(
            dir.path(),
            "Manifest.json",
            r#"{"1": {"title": "A", "path": "gone.md"}}"#,
        );
        let mut options = default_options(dir.path());
        options.space_key = Some("ENG".to_string());

        let plan = plan_push(None, options).await.unwrap();

        assert_eq!(plan.pages.len(), 2);
        assert!(plan.loaded_manifest.contains_key("1"));
    }

    #[tokio::test]
    async fn push_writes_no_manifest_once_the_pushed_directory_is_replaced_by_a_link() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(SequentialPageCreator {
                counter: Arc::new(AtomicUsize::new(0)),
                space_id: "100".to_string(),
            })
            .expect(1)
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        write_file_in(
            dir.path(),
            "pushed/page.md",
            "---\ntype: confluence\ninstance: https://site.test\ntitle: Page\nspace_key: ENG\n\
             ---\n\nBody.\n",
        );
        fs::create_dir(dir.path().join("outside")).unwrap();
        let api = test_api(&server);
        let pushed = dir.path().join("pushed");
        let plan = plan_push(Some(&api), default_options(&pushed))
            .await
            .unwrap();
        put_directory_link(&dir.path().join("outside"), &pushed);

        let err = apply_push(&api, plan, |_| {}).await.unwrap_err();

        assert_unrecorded(&format!("{err:#}"));
        assert!(!dir.path().join("outside").join(MANIFEST_FILE).exists());
    }

    #[test]
    fn push_refuses_a_manifest_that_is_not_a_regular_file() {
        let refused = |dir: &Path| {
            let err = read_manifest(dir).unwrap_err().to_string();
            assert!(err.contains("it is not a regular file"), "{err}");
        };
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join(MANIFEST_FILE)).unwrap();
        refused(dir.path());

        // Nothing opens the other end of the pipe, so a read would not return.
        #[cfg(unix)]
        {
            let dir = TempDir::new().unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(dir.path().join(MANIFEST_FILE))
                .status();
            assert!(made.unwrap().success());
            refused(dir.path());
        }
    }

    /// Applies a push of two new pages after the pushed directory is replaced
    /// by a link, answering the first page creation with `first` and any later
    /// one with an error, and returns the error.
    async fn stopped_with_no_manifest(
        token: CancellationToken,
        first: impl Respond + 'static,
    ) -> String {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(first)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("create failed"))
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pushed/a.md", "# Page A\n");
        write_file_in(dir.path(), "pushed/b.md", "# Page B\n");
        fs::create_dir(dir.path().join("outside")).unwrap();
        let api = test_api(&server);
        let pushed = dir.path().join("pushed");
        let plan = plan_push(Some(&api), default_options(&pushed))
            .await
            .unwrap();
        put_directory_link(&dir.path().join("outside"), &pushed);

        let err = interrupt::scope(token, apply_push(&api, plan, |_| {}))
            .await
            .unwrap_err();

        assert!(!dir.path().join("outside").join(MANIFEST_FILE).exists());
        format!("{err:#}")
    }

    fn page_a_created() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "1001",
            "title": "Page A",
            "status": "current",
            "spaceId": "100",
            "version": { "number": 1 }
        }))
    }

    fn assert_unrecorded(err: &str) {
        for part in [
            "manifest.json was not written",
            "is not recorded. Created: 1001. Updated: none",
            "the pushed directory is no longer",
        ] {
            assert!(err.contains(part), "{err}");
        }
        assert!(!err.contains("records the completed changes"), "{err}");
    }

    #[tokio::test]
    async fn a_push_that_fails_says_when_its_manifest_was_not_written() {
        let err = stopped_with_no_manifest(CancellationToken::new(), page_a_created()).await;
        assert_unrecorded(&err);
        assert!(err.contains("creating b.md"), "{err}");
    }

    #[tokio::test]
    async fn a_cancelled_push_says_when_its_manifest_was_not_written() {
        let token = CancellationToken::new();
        let cancel = crate::atlassian::interrupt::test_support::CancelOnRequest {
            token: token.clone(),
            response: page_a_created(),
        };
        let err = stopped_with_no_manifest(token, cancel).await;
        assert_unrecorded(&err);
        assert!(err.starts_with("Push cancelled."), "{err}");
    }

    /// The walk relies on this for a link swapped in while it runs, which
    /// `symlink_metadata` did not see.
    #[test]
    fn a_path_that_resolves_outside_the_pushed_directory_is_refused() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pushed/a.md", "a");
        write_file_in(dir.path(), "outside.md", "SECRET");
        let pushed = dir.path().join("pushed");
        let root = fs::canonicalize(&pushed).unwrap();

        assert!(resolve_inside(&pushed.join("a.md"), &pushed, &root).is_ok());
        let err = resolve_inside(&dir.path().join("outside.md"), &pushed, &root)
            .unwrap_err()
            .to_string();

        assert!(err.contains("resolves outside"), "{err}");
    }

    #[test]
    fn manifest_errors_name_what_could_not_be_done() {
        let dir = TempDir::new().unwrap();
        let none = dir.path().join("none");
        let err = write_manifest(&none, &BTreeMap::new()).unwrap_err();
        assert!(err.to_string().contains("Failed to write"), "{err:#}");

        // A file where a directory is expected is not a missing one, on Unix.
        #[cfg(unix)]
        {
            write_file_in(dir.path(), "file", "");
            let err = read_manifest(&dir.path().join("file/below")).unwrap_err();
            assert!(err.to_string().contains("Failed to resolve"), "{err:#}");
        }
    }

    #[test]
    fn a_push_that_wrote_nothing_stops_with_its_own_error() {
        let nowhere = Path::new("nowhere");
        let error = stop_push(
            anyhow::anyhow!("creating a.md"),
            nowhere,
            &BTreeMap::new(),
            false,
            &[],
            &[],
        );
        assert_eq!(format!("{error:#}"), "creating a.md");
    }

    // ── Which files a page may name as an image ─────────────────────────────

    /// Plans the push of a page naming `img/x.png`, changes the files with
    /// `change`, applies the plan, and returns the error, having checked that
    /// no attachment was sent.
    async fn refused_after_planning(change: impl Fn(&Path)) -> String {
        refused_after_planning_of("![x](img/x.png)", change).await
    }

    /// [`refused_after_planning`] for a page whose body is `body`.
    async fn refused_after_planning_of(body: &str, change: impl Fn(&Path)) -> String {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(SequentialPageCreator {
                counter: Arc::new(AtomicUsize::new(0)),
                space_id: "100".to_string(),
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/1001/child/attachment"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pushed/img/x.png", "png");
        write_file_in(dir.path(), "outside/x.png", "SECRET");
        write_file_in(
            dir.path(),
            "pushed/page.md",
            format!(
                "---\ntype: confluence\ninstance: https://site.test\ntitle: Page\nspace_key: ENG\n\
                 ---\n\n{body}\n"
            ),
        );
        let api = test_api(&server);
        let plan = plan_push(Some(&api), default_options(&dir.path().join("pushed")))
            .await
            .unwrap();
        change(dir.path());
        format!("{:#}", apply_push(&api, plan, |_| {}).await.unwrap_err())
    }

    #[cfg(unix)]
    #[test]
    fn push_refuses_an_image_once_the_pushed_directory_is_replaced_by_a_link() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pushed/x.png", "png");
        write_file_in(dir.path(), "outside/x.png", "SECRET");
        let pushed = dir.path().join("pushed");
        let canonical_root = fs::canonicalize(&pushed).unwrap();
        fs::rename(&pushed, dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), &pushed).unwrap();

        let err = resolve_local_image("page.md", &canonical_root, &canonical_root, "x.png")
            .unwrap_err()
            .to_string();

        assert!(err.contains("the pushed directory is no longer"), "{err}");
    }

    #[tokio::test]
    async fn push_does_not_upload_an_image_rewritten_after_planning() {
        let err = refused_after_planning(|dir| {
            fs::write(dir.join("pushed/img/x.png"), b"SECRET").unwrap();
        })
        .await;
        assert!(err.contains("changed after it was checked"), "{err}");
        assert!(err.contains("run the push again"), "{err}");
        assert!(!err.contains(r"\\?\"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_does_not_follow_a_link_put_in_place_of_an_image_after_planning() {
        // Holding what the image held, so only the link tells them apart.
        let err = refused_after_planning(|dir| {
            fs::write(dir.join("outside/x.png"), b"png").unwrap();
            let image = dir.join("pushed/img/x.png");
            fs::remove_file(&image).unwrap();
            std::os::unix::fs::symlink(dir.join("outside/x.png"), image).unwrap();
        })
        .await;
        assert!(err.contains("a link, or something other than"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_does_not_follow_a_link_put_in_place_of_a_directory_after_planning() {
        let err = refused_after_planning(|dir| {
            fs::rename(dir.join("pushed/img"), dir.join("moved")).unwrap();
            std::os::unix::fs::symlink(dir.join("outside"), dir.join("pushed/img")).unwrap();
        })
        .await;
        assert!(err.contains("a link, or something other than"), "{err}");
    }

    /// The error `plan_push` gives for a root page whose body is `image`,
    /// checking that the site was asked nothing.
    async fn refused_image(dir: &Path, image: &str) -> String {
        let server = MockServer::start().await;
        write_file_in(dir, "index.md", format!("# Home\n\n{image}\n"));
        let api = test_api(&server);
        let err = plan_push(Some(&api), default_options(dir))
            .await
            .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
        format!("{err:#}")
    }

    #[tokio::test]
    async fn push_refuses_a_file_that_is_not_an_image() {
        let dir = TempDir::new().unwrap();
        for name in [".env", "credentials", "spec.pdf", "clip.mp4", ".png"] {
            write_file_in(dir.path(), name, "secret");
        }
        for image in [
            "![x](.env)",
            "![x](credentials)",
            "![x](spec.pdf)",
            "![x](clip.mp4)",
            "![x](.png)",
            // Neither a query nor a fragment gives a file an image's name.
            "![x](.env?v=1)",
            "![x](.env#top)",
            "![x](%2Eenv)",
            // A missing file is refused for its name, not looked up.
            "![x](nope.txt)",
        ] {
            let err = refused_image(dir.path(), image).await;
            assert!(
                err.starts_with("index.md: Refusing to upload ")
                    && err.contains("must have one of the extensions"),
                "{image}: {err}"
            );
        }
        // Nothing before the `?` or `#` is an image, so the whole path is the
        // one that is looked up.
        for image in ["![x](.env?.png)", "![x](.env#.png)"] {
            let err = refused_image(dir.path(), image).await;
            assert!(
                err.starts_with("index.md: Failed to read image file "),
                "{image}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn push_takes_an_image_extension_in_any_case() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "Shot.PNG", TINY_PNG);
        write_file_in(dir.path(), "index.md", "# Home\n\n![x](Shot.PNG)\n");
        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        assert_eq!(plan.counts.attachments_uploaded, 1);
    }

    #[tokio::test]
    async fn push_refuses_an_image_over_the_size_limit() {
        let dir = TempDir::new().unwrap();
        let file = fs::File::create(dir.path().join("big.png")).unwrap();
        file.set_len(25 * 1024 * 1024 + 1).unwrap();
        let err = refused_image(dir.path(), "![x](big.png)").await;
        assert!(
            err.starts_with("index.md: Refusing to upload ")
                && err.contains("more than the 25 MiB"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn push_refuses_an_absolute_image_path_even_inside_the_directory() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pic.png", TINY_PNG);
        let absolute = dir
            .path()
            .join("pic.png")
            .display()
            .to_string()
            .replace('\\', "/");
        let encoded = absolute.replace('/', "%2F");
        for image in [
            format!("![x]({absolute})"),
            format!("![x]({encoded})"),
            "![x](/nowhere/pic.png)".to_string(),
            "![x](%2Fnowhere%2Fpic.png)".to_string(),
        ] {
            let err = refused_image(dir.path(), &image).await;
            assert!(
                err.starts_with("index.md: Refusing the absolute image path"),
                "{image}: {err}"
            );
            assert!(err.contains("the pushed directory"), "{err}");
        }
    }

    #[tokio::test]
    async fn push_refuses_a_percent_encoded_path_leading_out_of_the_directory() {
        let parent = TempDir::new().unwrap();
        write_file_in(parent.path(), "outside.png", TINY_PNG);
        let docs = parent.path().join("docs");
        fs::create_dir(&docs).unwrap();
        for image in ["![x](%2E%2E/outside.png)", "![x](..%2Foutside.png)"] {
            let err = refused_image(&docs, image).await;
            assert!(
                err.contains("resolves outside the pushed directory"),
                "{image}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_refuses_an_image_behind_a_linked_directory_leading_outside() {
        let outside = TempDir::new().unwrap();
        write_file_in(outside.path(), "pic.png", TINY_PNG);
        let dir = TempDir::new().unwrap();
        // The walk over the pages skips hidden entries, links among them.
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".assets")).unwrap();
        let err = refused_image(dir.path(), "![x](.assets/pic.png)").await;
        assert!(
            err.contains("resolves outside the pushed directory"),
            "{err}"
        );
    }

    /// A rooted path is refused without being looked up. Looked up, the file
    /// literally named with `%20` would be found, and the refusal would name
    /// it; not looked up, the path is decoded first.
    #[tokio::test]
    async fn push_does_not_look_up_a_rooted_image_path() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "my%20shot.png", TINY_PNG);
        let absolute = dir
            .path()
            .join("my%20shot.png")
            .display()
            .to_string()
            .replace('\\', "/");
        let err = refused_image(dir.path(), &format!("![x]({absolute})")).await;
        assert!(
            err.contains("Refusing the absolute image path") && err.contains("my shot.png`"),
            "{err}"
        );
    }

    /// Rooted paths that are not absolute, and shares. That they are not looked
    /// up is watched by `image_path_meant_never_looks_up_a_rooted_path`.
    #[cfg(windows)]
    #[tokio::test]
    async fn push_refuses_drive_relative_rooted_and_share_paths() {
        let dir = TempDir::new().unwrap();
        for image in [
            "![x](C:pic.png)",
            r"![x](\img\pic.png)",
            r"![x](\\\\host.invalid\share\pic.png)",
            "![x](%5C%5Chost.invalid%5Cshare%5Cpic.png)",
        ] {
            let err = refused_image(dir.path(), image).await;
            assert!(
                err.contains("Refusing the absolute image path"),
                "{image}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn push_leaves_links_to_other_files_alone() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), ".env", "secret");
        write_file_in(dir.path(), "spec.pdf", "pdf");
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\n[PDF](spec.pdf), [env](.env) and [away](/etc/hosts).\n",
        );
        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        assert_eq!(plan.counts.created, 1);
        assert_eq!(plan.counts.attachments_uploaded, 0);
    }

    // ── Titles, frontmatter, space resolution & link/image validation ────────

    #[tokio::test]
    async fn title_resolution_precedence_and_prefix_work() {
        let dir = TempDir::new().unwrap();
        // 1. Frontmatter `title` wins and preserves leading H1 in body:
        write_file_in(
            dir.path(),
            "fm.md",
            "---\ntitle: Explicit Title\nstatus: draft\n---\n# Body H1\n\nParagraph.\n",
        );
        // 2. Leading `# H1` (even after a UTF-8 BOM) with inline formatting becomes title and is stripped:
        write_file_in(
            dir.path(),
            "h1.md",
            "\u{feff}# Heading **One** `code`\n\nBody text.\n",
        );
        // 3. Fallback stem when body starts with H2 or paragraph:
        write_file_in(dir.path(), "my-guide.md", "## Section\n\nNo H1 here.\n");
        // 4. Nested `sub/index.md` without H1 falls back to directory name `sub`:
        write_file_in(dir.path(), "sub/index.md", "Plain body.\n");

        let mut opts = default_options(dir.path());
        opts.title_prefix = Some("Draft: ".to_string());
        let plan = plan_push(None, opts).await.unwrap();

        let by_path: BTreeMap<&str, &PlannedPage> =
            plan.pages.iter().map(|p| (p.path.as_str(), p)).collect();
        assert_eq!(by_path["fm.md"].title, "Draft: Explicit Title");
        assert_eq!(by_path["fm.md"].status, "draft");
        assert_eq!(by_path["h1.md"].title, "Draft: Heading One code");
        assert_eq!(by_path["my-guide.md"].title, "Draft: my-guide");
        assert_eq!(by_path["sub/index.md"].title, "Draft: sub");

        // Verify `fm.md` kept its `# Body H1` while `h1.md` stripped its H1:
        let fm_internal = plan
            .internal
            .iter()
            .find(|p| p.parsed.discovered.rel_path == "fm.md")
            .unwrap();
        assert_eq!(fm_internal.parsed.raw_adf.content[0].node_type, "heading");
        let h1_internal = plan
            .internal
            .iter()
            .find(|p| p.parsed.discovered.rel_path == "h1.md")
            .unwrap();
        assert_eq!(h1_internal.parsed.raw_adf.content[0].node_type, "paragraph");
    }

    #[tokio::test]
    async fn frontmatter_space_and_validation_errors_are_descriptive() {
        // Duplicate titles (case-insensitive):
        let dup = TempDir::new().unwrap();
        write_file_in(dup.path(), "a.md", "# Same Title");
        write_file_in(dup.path(), "b.md", "# same title");
        let err = plan_push(None, default_options(dup.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Duplicate page title"), "{err:#}");

        // `type: jira` refused:
        let jira_doc = TempDir::new().unwrap();
        write_file_in(jira_doc.path(), "index.md", "---\ntype: jira\n---\n# T");
        let err = plan_push(None, default_options(jira_doc.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("type: jira"), "{err:#}");

        // `type: bogus` refused:
        let other_doc = TempDir::new().unwrap();
        write_file_in(other_doc.path(), "index.md", "---\ntype: bogus\n---\n# T");
        let err = plan_push(None, default_options(other_doc.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("type: bogus"), "{err:#}");

        // `content_type: blogpost` refused:
        let blog_doc = TempDir::new().unwrap();
        write_file_in(
            blog_doc.path(),
            "index.md",
            "---\ntype: confluence\ncontent_type: blogpost\n---\n# Blog",
        );
        let err = plan_push(None, default_options(blog_doc.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blogpost"), "{err:#}");

        // Unsupported status refused:
        let bad_status = TempDir::new().unwrap();
        write_file_in(
            bad_status.path(),
            "index.md",
            "---\nstatus: archived\n---\n# T",
        );
        let err = plan_push(None, default_options(bad_status.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unsupported frontmatter `status"),
            "{err:#}"
        );

        // Blank `--space`, `--parent`, and `--message` refused:
        let ok_dir = TempDir::new().unwrap();
        write_file_in(ok_dir.path(), "index.md", "---\n---\n# Clean");
        let mut blank_space = default_options(ok_dir.path());
        blank_space.space_key = Some("   ".to_string());
        assert!(plan_push(None, blank_space)
            .await
            .unwrap_err()
            .to_string()
            .contains("space key must not be blank"));

        let mut blank_parent = default_options(ok_dir.path());
        blank_parent.parent_id = Some(" ".to_string());
        assert!(plan_push(None, blank_parent)
            .await
            .unwrap_err()
            .to_string()
            .contains("parent ID must not be blank"));

        let mut blank_msg = default_options(ok_dir.path());
        blank_msg.version_message = Some("   ".to_string());
        assert!(plan_push(None, blank_msg).await.is_err());

        // Space resolution: missing, conflicting, inferred from frontmatter, inferred from manifest, override warning:
        let mut no_space = default_options(ok_dir.path());
        no_space.space_key = None;
        assert!(plan_push(None, no_space.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("Space key is required"));

        // Inferred from manifest when frontmatter omits `space_key`:
        let mut m = BTreeMap::new();
        m.insert(
            "42".to_string(),
            PushManifestEntry {
                title: "Clean".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: None,
                space_key: Some("MNF".to_string()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(ok_dir.path(), &m).unwrap();
        let plan = plan_push(None, no_space).await.unwrap();
        assert_eq!(plan.space_key, "MNF");

        // Conflicting frontmatter `space_key` values across files:
        let conflict = TempDir::new().unwrap();
        write_file_in(conflict.path(), "a.md", "---\nspace_key: ONE\n---\n# A");
        write_file_in(conflict.path(), "b.md", "---\nspace_key: TWO\n---\n# B");
        let mut conflict_opts = default_options(conflict.path());
        conflict_opts.space_key = None;
        assert!(plan_push(None, conflict_opts)
            .await
            .unwrap_err()
            .to_string()
            .contains("Multiple `space_key` values"));

        // Explicit `--space` overrides frontmatter with a warning:
        let plan = plan_push(None, default_options(conflict.path()))
            .await
            .unwrap();
        assert_eq!(plan.space_key, "ENG");
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.warnings[0].contains("overridden by explicit space"));
    }

    /// What `--upload-images` would upload for an image at `target`, in a dry
    /// run of a body in `dir`: the one file's name, or the error.
    async fn upload_images_reads(dir: &Path, target: &str) -> Result<String, String> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"fields": {"attachment": []}})),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap();
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            &format!("![a]({target})\n"),
            EmbedOptions {
                upload_images: true,
                base_dir: Some(dir),
                dry_run: true,
                approve_uploads: None,
            },
        )
        .await
        .map_err(|err| format!("{err:#}"))?;
        let [warning] = outcome.warnings.as_slice() else {
            panic!("{target}: {:?}", outcome.warnings);
        };
        let (_, file) = warning.rsplit_once(std::path::MAIN_SEPARATOR).unwrap();
        Ok(file.to_string())
    }

    /// What `push` would upload for an image at `target` of a page in `dir`.
    fn push_reads(dir: &Path, target: &str) -> Result<String, String> {
        let root = fs::canonicalize(dir).unwrap();
        resolve_local_image("page.md", &root, &root, target)
            .map(|image| image.filename)
            .map_err(|err| {
                let message = format!("{err:#}");
                message
                    .strip_prefix("page.md: ")
                    .unwrap_or(&message)
                    .to_string()
            })
    }

    /// Both must upload `expected`, or both refuse with a message holding it.
    async fn assert_both_read(dir: &Path, target: &str, expected: Result<&str, &str>) {
        let push = push_reads(dir, target);
        let embed = upload_images_reads(dir, target).await;
        for (command, read) in [("push", push), ("--upload-images", embed)] {
            match (expected, &read) {
                (Ok(name), Ok(file)) => assert_eq!(file, name, "{command}: {target}"),
                (Err(part), Err(message)) => {
                    assert!(message.contains(part), "{command}: {target}: {message}");
                }
                _ => panic!("{command}: {target}: {read:?}, expected {expected:?}"),
            }
        }
    }

    #[tokio::test]
    async fn push_and_upload_images_read_a_query_or_fragment_alike() {
        let dir = TempDir::new().unwrap();
        for name in [
            "shot.png",
            "shot#2.png",
            "#1.png",
            "a b.png",
            "a%23b.png",
            "c#d.png",
        ] {
            write_file_in(dir.path(), name, TINY_PNG);
        }
        write_file_in(dir.path(), "secret.txt", "SECRET");

        for (target, name) in [
            ("shot.png?v=1", "shot.png"),
            ("shot.png#top", "shot.png"),
            ("shot.png?v=1#top", "shot.png"),
            ("shot.png?name=other.png", "shot.png"),
            ("shot.png#2.png", "shot.png"),
            ("shot.png?v=100%", "shot.png"),
            ("shot#2.png", "shot#2.png"),
            ("shot#2.png?v=1", "shot#2.png"),
            ("shot#2.png#top", "shot#2.png"),
            ("shot%232.png", "shot#2.png"),
            ("#1.png", "#1.png"),
            ("#1.png?v=1", "#1.png"),
            ("a%20b.png?v=1", "a b.png"),
            // As written it names a file, so it is not decoded.
            ("a%23b.png", "a%23b.png"),
            ("c%23d.png?v=1", "c#d.png"),
        ] {
            assert_both_read(dir.path(), target, Ok(name)).await;
        }

        for (target, part) in [
            // Dropping the query or fragment leaves no image.
            ("secret.txt?v=1", "one of the extensions"),
            ("secret.txt#x.png", "it does not exist"),
            // Windows reports a name with `?` as invalid, not as missing.
            ("secret.txt?x.png", "Failed to read image file"),
            // An encoded `?` or `#` starts neither.
            ("secret.txt%3Fx.png", "it does not exist"),
            ("secret.txt%23.png", "it does not exist"),
            ("shot.png%3Fv=1", "one of the extensions"),
            // Neither does one that decoding brings out.
            ("shot.png%3Fv=1.png", "it does not exist"),
            // The message names the file meant, when there is none.
            ("gone.png?v=1", "gone.png: it does not exist"),
            ("gone#2.png", "gone#2.png: it does not exist"),
            ("?only-query", "one of the extensions"),
            // Ending like an image, these are files and not anchors.
            ("#fig.png", "it does not exist"),
            ("#/a/b.png", "it does not exist"),
        ] {
            assert_both_read(dir.path(), target, Err(part)).await;
        }

        // A name can hold `?` where the file system allows it.
        #[cfg(unix)]
        {
            write_file_in(dir.path(), "shot?2.png", TINY_PNG);
            for target in ["shot?2.png", "shot?2.png?v=1", "shot%3F2.png"] {
                assert_both_read(dir.path(), target, Ok("shot?2.png")).await;
            }
        }
    }

    #[tokio::test]
    async fn a_query_or_fragment_does_not_lead_to_another_image() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "shot.png", TINY_PNG);
        write_file_in(dir.path(), "other.png", TINY_PNG);
        // Unix follows `..` only out of a directory that is there.
        write_file_in(dir.path(), "shot.png#/keep", "x");
        write_file_in(dir.path(), "c#/keep", "x");
        #[cfg(unix)]
        write_file_in(dir.path(), "shot.png?v=/keep", "x");

        for target in [
            "shot.png#/../other.png",
            "shot.png?v=%2F..%2Fother.png",
            "shot.png?v=1#/../other.png",
        ] {
            assert_both_read(dir.path(), target, Ok("shot.png")).await;
        }
        // With no image before the `#`, a directory's name may hold it.
        for target in ["c#/../other.png", "c#/../other.png?v=1"] {
            assert_both_read(dir.path(), target, Ok("other.png")).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_query_or_fragment_opens_no_way_around_the_image_rules() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "outside.png", TINY_PNG);
        write_file_in(dir.path(), "pages/shot.png", TINY_PNG);
        write_file_in(dir.path(), "pages/dir.png/inner", "x");
        write_file_in(dir.path(), "pages/big.png", vec![0; 25 * 1024 * 1024 + 1]);
        let pages = dir.path().join("pages");
        symlink("shot.png", pages.join("link#1.png")).unwrap();
        symlink(dir.path().join("outside.png"), pages.join("out.png")).unwrap();
        symlink(dir.path(), pages.join("up")).unwrap();
        let absolute = dir.path().join("outside.png");
        let absolute = absolute.to_str().unwrap();
        let encoded = absolute.replace('/', "%2F");

        for (target, part) in [
            (
                format!("{absolute}?v=1"),
                "Refusing the absolute image path",
            ),
            (format!("{absolute}#x"), "Refusing the absolute image path"),
            (format!("{encoded}?v=1"), "Refusing the absolute image path"),
            (
                format!("{encoded}?v=100%"),
                "Refusing the absolute image path",
            ),
            (
                format!("{encoded}%3Fv=1"),
                "Refusing the absolute image path",
            ),
            ("../outside.png?v=1".to_string(), "resolves outside"),
            ("..%2Foutside.png#x".to_string(), "resolves outside"),
            ("%2E%2E/outside.png?v=%".to_string(), "resolves outside"),
            ("up/outside.png?v=1".to_string(), "resolves outside"),
            // A link whose name holds `#` is not passed over for `link`.
            ("link#1.png".to_string(), "Refusing the symbolic link"),
            ("link%231.png?v=1".to_string(), "Refusing the symbolic link"),
            ("out.png?v=1".to_string(), "Refusing the symbolic link"),
            ("dir.png#x".to_string(), "is not a regular file"),
            ("big.png?v=1".to_string(), "MiB"),
        ] {
            assert_both_read(&pages, &target, Err(part)).await;
        }
    }

    #[tokio::test]
    async fn push_attaches_images_named_with_and_without_a_query_or_fragment() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "shot.png", TINY_PNG);
        write_file_in(dir.path(), "shot#2.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\n![a](shot.png?v=1)\n\n![b](shot#2.png)\n\n![c](shot.png#top)\n",
        );

        let plan = plan_push(None, default_options(dir.path())).await.unwrap();

        // `shot.png` once, however its two references are written.
        assert_eq!(plan.counts.attachments_uploaded, 2);
    }

    #[tokio::test]
    async fn image_and_link_edge_cases_percent_encoding_and_collisions() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "shared/my diagram.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\n\
             ![Encoded](shared/my%20diagram.png?cache=1#view)\n\n\
             ![Duplicate](shared/my%20diagram.png)\n\n\
             ![External](https://example.com/banner.png)\n\n\
             Links: [Guide](sub/my%20guide.md#setup), [Same](#top), [PDF](spec.pdf), [Web](https://example.com).\n",
        );
        write_file_in(dir.path(), "sub/index.md", "# Sub Container\n");
        write_file_in(
            dir.path(),
            "sub/my guide.md",
            "---\nstatus: historical\npage_id: \"999\"\n---\n# My Guide\n\nBack to [Home](../index.md) and\n\n![Shared](../shared/my%20diagram.png)\n",
        );

        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        assert_eq!(plan.counts.created, 3);
        // `index.md` deduplicates the two references to `my diagram.png`, and `sub/my guide.md` uploads its own copy:
        assert_eq!(plan.counts.attachments_uploaded, 2);
        // Untracked file with frontmatter `page_id` emits a clear warning:
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("frontmatter `page_id: 999` is ignored")));

        // Missing local image refused:
        let missing_img = TempDir::new().unwrap();
        write_file_in(
            missing_img.path(),
            "index.md",
            "# Home\n\n![Missing](nope.png)\n",
        );
        assert!(plan_push(None, default_options(missing_img.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("does not exist"));

        // Directory used as image refused:
        fs::create_dir_all(missing_img.path().join("adir.png")).unwrap();
        write_file_in(
            missing_img.path(),
            "index.md",
            "# Home\n\n![Dir](adir.png)\n",
        );
        assert!(plan_push(None, default_options(missing_img.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));

        // Two different local files with the same attachment basename on one page refused:
        let basename_clash = TempDir::new().unwrap();
        write_file_in(basename_clash.path(), "a/pic.png", TINY_PNG);
        write_file_in(basename_clash.path(), "b/pic.png", TINY_PNG);
        write_file_in(
            basename_clash.path(),
            "index.md",
            "# Home\n\n![One](a/pic.png)\n\n![Two](b/pic.png)\n",
        );
        assert!(plan_push(None, default_options(basename_clash.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("same attachment filename"));

        // Broken relative `.md` link refused:
        let broken_link = TempDir::new().unwrap();
        write_file_in(
            broken_link.path(),
            "index.md",
            "# Home\n\nSee [Missing](missing.md).\n",
        );
        assert!(plan_push(None, default_options(broken_link.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("does not match any Markdown file"));
    }

    // ── Resolved paths in messages (rust-works/jiraiya#929) ─────────────────

    #[tokio::test]
    async fn same_filename_error_shows_both_files_without_the_verbatim_prefix() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "a/pic.png", TINY_PNG);
        write_file_in(dir.path(), "b/pic.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\n![One](a/pic.png)\n\n![Two](b/pic.png)\n",
        );
        let root = fs::canonicalize(dir.path()).unwrap();

        let err = plan_push(None, default_options(dir.path()))
            .await
            .unwrap_err()
            .to_string();

        let both = format!(
            "({} and {})",
            display_path(&root.join("a").join("pic.png")),
            display_path(&root.join("b").join("pic.png"))
        );
        assert!(err.contains(&both) && !err.contains(r"\\?\"), "{err}");
    }

    #[test]
    fn hashing_error_shows_the_file_without_the_verbatim_prefix() {
        let dir = TempDir::new().unwrap();
        let gone = fs::canonicalize(dir.path()).unwrap().join("gone.png");

        let err = read_image_file(&gone).unwrap_err().to_string();

        assert_eq!(
            err,
            format!("Failed to read image file {}", display_path(&gone))
        );
        assert!(!err.contains(r"\\?\"), "{err}");
    }

    /// A push gives the resolver its resolved directory, which it resolves
    /// again for each image.
    #[test]
    fn unresolvable_pushed_directory_is_shown_without_the_verbatim_prefix() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "pic.png", TINY_PNG);
        let gone = fs::canonicalize(dir.path()).unwrap().join("gone");

        let err = resolve_image_file(
            "pic.png",
            &ImageDir {
                base: dir.path(),
                root: &gone,
                base_name: "the Markdown file's directory",
                root_name: "the pushed directory",
            },
        )
        .err()
        .unwrap()
        .to_string();

        assert_eq!(
            err,
            format!("Failed to resolve directory {}", display_path(&gone))
        );
        assert!(!err.contains(r"\\?\"), "{err}");
    }

    // ── End-to-end wiremock push, two-pass links/images & idempotent re-push ─

    #[tokio::test]
    async fn single_pass_push_creates_pages_without_put_when_no_images_or_forward_links() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;

        let counter = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(SequentialPageCreator {
                counter: Arc::clone(&counter),
                space_id: "100".to_string(),
            })
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# Root Page\n\nWelcome.\n");
        // Backward link to `index.md` is already resolved during Pass 1!
        write_file_in(
            dir.path(),
            "child.md",
            "# Child Page\n\nBack to [Root](index.md#top).\n",
        );

        let api = test_api(&server);
        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert!(plan.has_changes());
        assert_eq!(plan.counts.created, 2);

        let mut events = Vec::new();
        let report = apply_push(&api, plan, |ev| events.push(ev.clone()))
            .await
            .unwrap();
        assert_eq!(report.created_ids, vec!["1001", "1002"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].outcome, "created");
        assert_eq!(events[1].outcome, "created");

        // Verify 0 PUT requests were needed!
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() != "PUT"));
        let posts: Vec<&Request> = requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/wiki/api/v2/pages")
            .collect();
        assert_eq!(posts.len(), 2);
        let child_post: Value = serde_json::from_slice(&posts[1].body).unwrap();
        assert_eq!(child_post["parentId"], "1001");
        let child_adf_str = child_post["body"]["value"].as_str().unwrap();
        assert!(
            child_adf_str.contains(&format!("{}/wiki/spaces/ENG/pages/1001#top", server.uri())),
            "{child_adf_str}"
        );

        let manifest = read_manifest(dir.path()).unwrap();
        assert_eq!(manifest["1001"].path, "index.md");
        assert_eq!(manifest["1002"].parent_id.as_deref(), Some("1001"));
    }

    #[tokio::test]
    async fn two_pass_push_uploads_images_rewrites_forward_links_and_repushes_idempotently() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;

        let counter = Arc::new(AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(SequentialPageCreator {
                counter: Arc::clone(&counter),
                space_id: "100".to_string(),
            })
            .mount(&server)
            .await;

        // `upload_attachment` checks existing attachments first via v2, then POSTs multipart to v1.
        // Return NO `extensions.fileId` on the upload response so `lookup_file_id` fallback is exercised too!
        let file_uuid = "22222222-3333-4444-5555-666666666666";
        let uploaded = Arc::new(AtomicUsize::new(0));
        let uploaded_for_list = Arc::clone(&uploaded);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1001/attachments"))
            .respond_with(move |_: &Request| {
                if uploaded_for_list.load(Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(200).set_body_json(json!({"results": []}))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "results": [{
                            "id": "att900",
                            "title": "chart.png",
                            "fileId": file_uuid,
                            "version": { "number": 1 }
                        }]
                    }))
                }
            })
            .mount(&server)
            .await;

        let uploaded_for_post = Arc::clone(&uploaded);
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/1001/child/attachment"))
            .respond_with(move |_: &Request| {
                uploaded_for_post.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "results": [{
                        "id": "att900",
                        "title": "chart.png",
                        "version": { "number": 1 }
                    }]
                }))
            })
            .mount(&server)
            .await;

        // Track the latest ADF written via PUT to page 1001 so the subsequent idempotent re-push reads it back!
        let stored_1001: Arc<std::sync::Mutex<Value>> = Arc::new(std::sync::Mutex::new(
            json!({"version": 1, "type": "doc", "content": []}),
        ));
        let stored_1001_get = Arc::clone(&stored_1001);
        let version_1001 = Arc::new(AtomicUsize::new(1));
        let version_1001_get = Arc::clone(&version_1001);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1001"))
            .respond_with(move |_: &Request| {
                let adf = stored_1001_get.lock().unwrap().clone();
                let ver = version_1001_get.load(Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "1001",
                    "title": "Overview",
                    "status": "current",
                    "spaceId": "100",
                    "version": { "number": ver },
                    "body": {
                        "atlas_doc_format": {
                            "value": serde_json::to_string(&adf).unwrap()
                        }
                    }
                }))
            })
            .mount(&server)
            .await;

        let stored_1001_put = Arc::clone(&stored_1001);
        let version_1001_put = Arc::clone(&version_1001);
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/1001"))
            .respond_with(move |req: &Request| {
                let payload: Value = serde_json::from_slice(&req.body).unwrap();
                // Simulate Confluence Cloud server-side normalization on save:
                // 1) inserting `/Details` before `#sec` on `/pages/1002#sec`
                // 2) populating `width`/`widthType`/`height` on un-sized `file` media.
                let mutated_str = payload["body"]["value"]
                    .as_str()
                    .unwrap()
                    .replace("/pages/1002#sec", "/pages/1002/Details#sec");
                let mut adf_val: Value = serde_json::from_str(&mutated_str).unwrap();
                if let Some(bq) = adf_val["content"].as_array_mut().and_then(|c| c.get_mut(1)) {
                    if let Some(ms) = bq["content"].as_array_mut().and_then(|c| c.get_mut(0)) {
                        ms["attrs"]["width"] = json!(1);
                        ms["attrs"]["widthType"] = json!("pixel");
                        if let Some(m) = ms["content"].as_array_mut().and_then(|c| c.get_mut(0)) {
                            m["attrs"]["width"] = json!(1);
                            m["attrs"]["height"] = json!(1);
                        }
                    }
                }
                *stored_1001_put.lock().unwrap() = adf_val;
                let next_ver = payload["version"]["number"].as_u64().unwrap() as usize;
                version_1001_put.store(next_ver, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "1001",
                    "version": { "number": next_ver }
                }))
            })
            .mount(&server)
            .await;

        // Adjust 1002's stored body to match filled localIds:
        let mut doc_1002 = markdown_to_adf("Detailed section.\n").unwrap();
        fill_missing_local_ids(&mut doc_1002);
        mount_existing_page(
            &server,
            "1002",
            "100",
            "Details",
            "current",
            1,
            Some("1001"),
            serde_json::to_value(&doc_1002).unwrap(),
        )
        .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "assets/chart.png", TINY_PNG);
        // Include a local image inside a blockquote so `strip_local_media_and_rewrite_links`
        // also exercises the empty-container paragraph safeguard in Pass 1!
        write_file_in(
            dir.path(),
            "index.md",
            "# Overview\n\nSee [Details](sub/index.md#sec).\n\n> ![Chart](assets/chart.png)\n",
        );
        write_file_in(
            dir.path(),
            "sub/index.md",
            "# Details\n\nDetailed section.\n",
        );

        let api = test_api(&server);
        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert_eq!(plan.counts.created, 2);
        assert_eq!(plan.counts.attachments_uploaded, 1);

        let report = apply_push(&api, plan, |_| {}).await.unwrap();
        assert_eq!(report.counts.created, 2);
        assert_eq!(report.counts.attachments_uploaded, 1);
        assert_eq!(report.pages[0].version, Some(2));
        assert_eq!(report.pages[0].attachments_uploaded, vec!["chart.png"]);

        let final_1001 = serde_json::to_string(&*stored_1001.lock().unwrap()).unwrap();
        assert!(final_1001.contains(file_uuid), "{final_1001}");
        assert!(final_1001.contains("contentId-1001"), "{final_1001}");
        assert!(
            final_1001.contains(&format!(
                "{}/wiki/spaces/ENG/pages/1002/Details#sec",
                server.uri()
            )),
            "{final_1001}"
        );

        // Now run a second push on the exact same directory: must be 100% idempotent!
        let req_count_before = server.received_requests().await.unwrap().len();
        let replan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert!(
            !replan.has_changes(),
            "expected 0 changes: {:?}",
            replan.pages
        );
        assert_eq!(replan.counts.unchanged, 2);
        assert_eq!(replan.counts.created, 0);
        assert_eq!(replan.counts.updated, 0);

        let rereport = apply_push(&api, replan, |_| {}).await.unwrap();
        assert_eq!(rereport.counts.unchanged, 2);
        let after_reqs = server.received_requests().await.unwrap();
        for req in &after_reqs[req_count_before..] {
            assert_eq!(
                req.method.as_str(),
                "GET",
                "unexpected mutation on idempotent re-push: {} {}",
                req.method,
                req.url
            );
        }
    }

    /// Adds the dimensions Confluence gives an image it stores that has none,
    /// as it does for one shown in a line and for one in a block.
    fn size_stored_images(node: &mut Value) {
        let kind = node["type"].as_str().unwrap_or_default().to_string();
        if kind == "mediaInline" {
            for (key, size) in [("width", 16), ("height", 16)] {
                if node["attrs"][key].is_null() {
                    node["attrs"][key] = json!(size);
                }
            }
        }
        // Only a block image that has no size is given one.
        if kind == "mediaSingle" && node["attrs"]["width"].is_null() {
            node["attrs"]["width"] = json!(1);
            node["attrs"]["widthType"] = json!("pixel");
        }
        if kind == "media" {
            for key in ["width", "height"] {
                if node["attrs"][key].is_null() {
                    node["attrs"][key] = json!(1);
                }
            }
        }
        if let Some(children) = node["content"].as_array_mut() {
            for child in children {
                size_stored_images(child);
            }
        }
    }

    /// A mock Confluence that holds one page, `chart.png` uploaded to it, and
    /// the folder pushed to it.
    struct PushedPage {
        server: MockServer,
        api: ConfluenceApi,
        dir: TempDir,
        stored: Arc<std::sync::Mutex<Value>>,
        uploaded: Arc<AtomicUsize>,
        created: Arc<std::sync::Mutex<Vec<Value>>>,
    }

    /// Pushes a folder of the one page `markdown`, with `assets/chart.png`, to
    /// a new mock Confluence.
    async fn push_page_with_chart(markdown: &str) -> PushedPage {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;

        let created: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
        let created_log = Arc::clone(&created);
        let creator = SequentialPageCreator {
            counter: Arc::new(AtomicUsize::new(0)),
            space_id: "100".to_string(),
        };
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(move |req: &Request| {
                created_log
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&req.body).unwrap());
                creator.respond(req)
            })
            .mount(&server)
            .await;

        let file_uuid = "22222222-3333-4444-5555-666666666666";
        let uploaded = Arc::new(AtomicUsize::new(0));
        let uploaded_for_list = Arc::clone(&uploaded);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1001/attachments"))
            .respond_with(move |_: &Request| {
                let results = if uploaded_for_list.load(Ordering::SeqCst) == 0 {
                    json!([])
                } else {
                    json!([{"id": "att900", "title": "chart.png", "fileId": file_uuid,
                            "version": {"number": 1}}])
                };
                ResponseTemplate::new(200).set_body_json(json!({ "results": results }))
            })
            .mount(&server)
            .await;
        let uploaded_for_post = Arc::clone(&uploaded);
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/1001/child/attachment"))
            .respond_with(move |_: &Request| {
                uploaded_for_post.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "results": [{"id": "att900", "title": "chart.png",
                                 "version": {"number": 1}}]
                }))
            })
            .mount(&server)
            .await;

        let stored: Arc<std::sync::Mutex<Value>> = Arc::new(std::sync::Mutex::new(
            json!({"version": 1, "type": "doc", "content": []}),
        ));
        let stored_get = Arc::clone(&stored);
        let version = Arc::new(AtomicUsize::new(1));
        let version_get = Arc::clone(&version);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1001"))
            .respond_with(move |_: &Request| {
                let adf = stored_get.lock().unwrap().clone();
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "1001",
                    "title": "Overview",
                    "status": "current",
                    "spaceId": "100",
                    "version": {"number": version_get.load(Ordering::SeqCst)},
                    "body": {"atlas_doc_format": {"value": serde_json::to_string(&adf).unwrap()}}
                }))
            })
            .mount(&server)
            .await;
        let stored_put = Arc::clone(&stored);
        let version_put = Arc::clone(&version);
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/1001"))
            .respond_with(move |req: &Request| {
                let payload: Value = serde_json::from_slice(&req.body).unwrap();
                let mut adf: Value =
                    serde_json::from_str(payload["body"]["value"].as_str().unwrap()).unwrap();
                size_stored_images(&mut adf);
                *stored_put.lock().unwrap() = adf;
                let next = payload["version"]["number"].as_u64().unwrap() as usize;
                version_put.store(next, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "1001", "version": {"number": next}}))
            })
            .mount(&server)
            .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "assets/chart.png", TINY_PNG);
        write_file_in(dir.path(), "index.md", markdown);
        let api = test_api(&server);
        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert_eq!(plan.counts.attachments_uploaded, 1, "{plan:?}");
        let report = apply_push(&api, plan, |_| {}).await.unwrap();
        assert_eq!(report.counts.attachments_uploaded, 1);
        assert_eq!(uploaded.load(Ordering::SeqCst), 1);
        PushedPage {
            server,
            api,
            dir,
            stored,
            uploaded,
            created,
        }
    }

    impl PushedPage {
        /// Pushes the folder again, and checks that it uploaded and wrote
        /// nothing.
        async fn assert_push_again_changes_nothing(&self) {
            let before = self.server.received_requests().await.unwrap().len();
            let replan = plan_push(Some(&self.api), default_options(self.dir.path()))
                .await
                .unwrap();
            assert!(!replan.has_changes(), "{:?}", replan.pages);
            assert_eq!(replan.counts.attachments_uploaded, 0);
            assert_eq!(replan.counts.attachments_updated, 0);
            apply_push(&self.api, replan, |_| {}).await.unwrap();
            let after = self.server.received_requests().await.unwrap();
            for req in &after[before..] {
                assert_eq!(req.method.as_str(), "GET", "{} {}", req.method, req.url);
            }
            assert_eq!(self.uploaded.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn push_uploads_an_image_among_text_once_and_a_second_push_changes_nothing() {
        // Issue rust-works/jiraiya#980.
        let page = push_page_with_chart(
            "# Overview\n\nThe ![Chart](assets/chart.png) icon sits among text, and so does \
             ![Chart](assets/chart.png?v=2).\n\n- a list item ![Chart](assets/chart.png)\n\n\
             ![Chart](assets/chart.png)\n",
        )
        .await;

        // The page is created without the images, which have no file yet.
        let creates = page.created.lock().unwrap().clone();
        let first = creates[0]["body"]["value"].as_str().unwrap();
        assert!(!first.contains("jiraiya-push-inline"), "{first}");
        assert!(!first.contains("mediaInline"), "{first}");
        // Then written with each, as media of the page's attachment.
        let written = serde_json::to_string(&*page.stored.lock().unwrap()).unwrap();
        assert!(!written.contains("jiraiya-push-inline"), "{written}");
        assert_eq!(
            written.matches(r#""type":"mediaInline""#).count(),
            3,
            "{written}"
        );
        assert_eq!(
            written
                .matches(
                    r#""attrs":{"alt":"Chart","collection":"contentId-1001","height":16,"id":"22222222-3333-4444-5555-666666666666","type":"image","width":16}"#
                )
                .count(),
            3,
            "{written}"
        );
        assert!(!written.contains("chart.png"), "{written}");

        page.assert_push_again_changes_nothing().await;
    }

    #[tokio::test]
    async fn a_file_shown_at_one_size_and_at_its_own_is_not_rewritten_by_each_push() {
        let page = push_page_with_chart(
            "# Overview\n\nSized ![a](assets/chart.png){width=20} and not ![a](assets/chart.png), \
             and ![a](assets/chart.png){height=30}.\n",
        )
        .await;
        let written = serde_json::to_string(&*page.stored.lock().unwrap()).unwrap();
        assert!(written.contains(r#""width":20"#), "{written}");
        assert!(written.contains(r#""height":30"#), "{written}");
        page.assert_push_again_changes_nothing().await;
    }

    /// The page `markdown`, pushed and stored, and what was stored.
    async fn stored_block_images(markdown: &str) -> (PushedPage, String) {
        let page = push_page_with_chart(markdown).await;
        let written = serde_json::to_string(&*page.stored.lock().unwrap()).unwrap();
        assert_eq!(
            written.matches(r#""type":"mediaSingle""#).count(),
            markdown.matches("![a](").count(),
            "{written}"
        );
        (page, written)
    }

    // Issue rust-works/jiraiya#988: one file shown as several block images.

    #[tokio::test]
    async fn a_file_as_two_block_images_one_sized_and_one_not_is_not_rewritten() {
        let (page, written) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png){width=20}\n\n![a](assets/chart.png)\n",
        )
        .await;
        assert!(written.contains(r#""width":20"#), "{written}");
        page.assert_push_again_changes_nothing().await;
    }

    #[tokio::test]
    async fn a_file_as_two_block_images_the_unsized_one_first_is_not_rewritten() {
        let (page, _) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png)\n\n![a](assets/chart.png){width=20}\n",
        )
        .await;
        page.assert_push_again_changes_nothing().await;
    }

    /// A block image's own height is `imageHeight`: `height` is not read.
    #[tokio::test]
    async fn a_file_as_two_block_images_one_sized_by_height_is_not_rewritten() {
        let (page, written) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png){imageHeight=30}\n\n![a](assets/chart.png)\n",
        )
        .await;
        assert!(written.contains(r#""height":30"#), "{written}");
        page.assert_push_again_changes_nothing().await;
    }

    #[tokio::test]
    async fn a_file_as_two_block_images_sized_differently_is_not_rewritten() {
        let (page, _) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png){width=20}\n\n![a](assets/chart.png){width=40}\n",
        )
        .await;
        page.assert_push_again_changes_nothing().await;
    }

    #[tokio::test]
    async fn a_file_as_three_block_images_is_not_rewritten() {
        let (page, _) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png)\n\n![a](assets/chart.png){width=20}\n\n\
             ![a](assets/chart.png){imageHeight=30}\n",
        )
        .await;
        page.assert_push_again_changes_nothing().await;
    }

    #[tokio::test]
    async fn changing_a_sized_block_image_of_a_file_shown_twice_is_a_change() {
        let (page, _) = stored_block_images(
            "# Overview\n\n![a](assets/chart.png){width=20}\n\n![a](assets/chart.png)\n",
        )
        .await;
        for changed in [
            "# Overview\n\n![a](assets/chart.png){width=30}\n\n![a](assets/chart.png)\n",
            "# Overview\n\n![a](assets/chart.png){width=20}\n",
            "# Overview\n\n![a](assets/chart.png){width=20}\n\n![a](assets/chart.png)\n\n\
             ![a](assets/chart.png)\n",
        ] {
            write_file_in(page.dir.path(), "index.md", changed);
            let replan = plan_push(Some(&page.api), default_options(page.dir.path()))
                .await
                .unwrap();
            assert!(replan.has_changes(), "{changed}: {:?}", replan.pages);
        }
    }

    /// A size Confluence added cannot be told from one that was written, so
    /// taking `{width=50}` off an image is not seen as a change. A block image
    /// is the same.
    #[tokio::test]
    async fn dropping_the_width_of_an_inline_image_is_a_known_limit() {
        let page =
            push_page_with_chart("# Overview\n\nSee ![a](assets/chart.png){width=50}.\n").await;
        write_file_in(
            page.dir.path(),
            "index.md",
            "# Overview\n\nSee ![a](assets/chart.png).\n",
        );
        page.assert_push_again_changes_nothing().await;
    }

    /// A file can be a block image and an inline one on the same page; each
    /// kind is told apart by its own place, whatever the other's.
    #[tokio::test]
    async fn a_file_as_block_and_inline_images_of_different_sizes_is_not_rewritten() {
        let page = push_page_with_chart(
            "# Overview\n\n![a](assets/chart.png){width=20}\n\nText ![a](assets/chart.png) \
             and ![a](assets/chart.png){width=30}.\n\n![a](assets/chart.png)\n",
        )
        .await;
        let written = serde_json::to_string(&*page.stored.lock().unwrap()).unwrap();
        assert_eq!(
            written.matches(r#""type":"mediaSingle""#).count(),
            2,
            "{written}"
        );
        assert_eq!(
            written.matches(r#""type":"mediaInline""#).count(),
            2,
            "{written}"
        );
        assert!(written.contains(r#""width":30"#), "{written}");
        page.assert_push_again_changes_nothing().await;
    }

    /// A size Confluence added cannot be told from one that was written, so
    /// taking `{width=20}` off a block image is not seen as a change either,
    /// nor is taking it off one of a file shown twice.
    #[tokio::test]
    async fn dropping_the_width_of_a_block_image_is_a_known_limit() {
        let page = push_page_with_chart("# Overview\n\n![a](assets/chart.png){width=20}\n").await;
        write_file_in(
            page.dir.path(),
            "index.md",
            "# Overview\n\n![a](assets/chart.png)\n",
        );
        page.assert_push_again_changes_nothing().await;

        let page = push_page_with_chart(
            "# Overview\n\n![a](assets/chart.png){width=20}\n\n![a](assets/chart.png)\n",
        )
        .await;
        write_file_in(
            page.dir.path(),
            "index.md",
            "# Overview\n\n![a](assets/chart.png)\n\n![a](assets/chart.png)\n",
        );
        page.assert_push_again_changes_nothing().await;
    }

    #[test]
    fn the_dimensions_confluence_adds_to_an_inline_image_are_not_a_change() {
        let inline = |attrs: Value| {
            json!({"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": attrs}]}]})
        };
        let sized = inline(json!({"id": "f", "collection": "c", "type": "image",
                                  "width": 16, "height": 16}));
        let unsized_ = inline(json!({"id": "f", "collection": "c", "type": "image"}));
        let written: AdfDocument = serde_json::from_value(unsized_).unwrap();
        let normalized = normalize_stored_for_push(&sized, &written, "https://site.test");
        assert!(same_body(&written, &normalized));
        // A size the page was written with is its own.
        let written_sized: AdfDocument = serde_json::from_value(inline(
            json!({"id": "f", "collection": "c", "type": "image", "width": 20, "height": 20}),
        ))
        .unwrap();
        let normalized = normalize_stored_for_push(&sized, &written_sized, "https://site.test");
        assert!(!same_body(&written_sized, &normalized));
        // Each of a file's images is told apart by its place.
        let twice = |first: Value, second: Value| {
            json!({"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": first},
                {"type": "text", "text": " "},
                {"type": "mediaInline", "attrs": second}]}]})
        };
        let attrs = |extra: Value| {
            let mut base = json!({"id": "f", "collection": "c", "type": "image"});
            base.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            base
        };
        let written: AdfDocument =
            serde_json::from_value(twice(attrs(json!({"width": 20})), attrs(json!({})))).unwrap();
        let stored = twice(
            attrs(json!({"width": 20, "height": 12})),
            attrs(json!({"width": 16, "height": 16})),
        );
        let normalized = normalize_stored_for_push(&stored, &written, "https://site.test");
        assert!(same_body(&written, &normalized));
        // A change to the one that was sized is one.
        let stored = twice(
            attrs(json!({"width": 30, "height": 12})),
            attrs(json!({"width": 16, "height": 16})),
        );
        let normalized = normalize_stored_for_push(&stored, &written, "https://site.test");
        assert!(!same_body(&written, &normalized));
        // Another file's size is not set aside.
        let other: AdfDocument = serde_json::from_value(inline(
            json!({"id": "g", "collection": "c", "type": "image"}),
        ))
        .unwrap();
        let normalized = normalize_stored_for_push(&sized, &other, "https://site.test");
        assert!(!same_body(&other, &normalized));
    }

    #[test]
    fn the_dimensions_confluence_adds_to_a_block_image_are_told_apart_by_place() {
        let block = |outer: Value, inner: Value| {
            let mut media = json!({"id": "f", "collection": "c", "type": "file"});
            media
                .as_object_mut()
                .unwrap()
                .extend(inner.as_object().unwrap().clone());
            let mut single = json!({"layout": "center"});
            single
                .as_object_mut()
                .unwrap()
                .extend(outer.as_object().unwrap().clone());
            json!({"type": "mediaSingle", "attrs": single,
                   "content": [{"type": "media", "attrs": media}]})
        };
        let doc = |blocks: Vec<Value>| json!({"type": "doc", "version": 1, "content": blocks});
        let none = || block(json!({}), json!({}));
        let added = || {
            block(
                json!({"width": 1, "widthType": "pixel"}),
                json!({"width": 1, "height": 1}),
            )
        };
        let sized = || block(json!({"width": 20}), json!({"height": 1}));
        let check = |written: Vec<Value>, stored: Vec<Value>| {
            let written: AdfDocument = serde_json::from_value(doc(written)).unwrap();
            let normalized = normalize_stored_for_push(&doc(stored), &written, "https://site.test");
            same_body(&written, &normalized)
        };
        // One file, sized in one place and not in another, in either order.
        assert!(check(vec![sized(), none()], vec![sized(), added()]));
        assert!(check(vec![none(), sized()], vec![added(), sized()]));
        assert!(check(
            vec![none(), sized(), none()],
            vec![added(), sized(), added()]
        ));
        // A change to the sized one is one.
        let moved = block(json!({"width": 30}), json!({"height": 1}));
        assert!(!check(vec![sized(), none()], vec![moved, added()]));
        // So is one that is not in the place it was written in.
        assert!(!check(vec![sized(), none()], vec![added(), sized()]));
        // And an image more, or fewer.
        assert!(!check(vec![sized()], vec![sized(), added()]));
        assert!(!check(vec![sized(), none()], vec![sized()]));
    }

    // ── The image rules hold for an image among text (rust-works/jiraiya#980) ──

    /// `image`, written among text, as the page `refused_image` plans.
    fn among_text(image: &str) -> String {
        format!("see {image} here")
    }

    #[tokio::test]
    async fn push_refuses_a_file_among_text_that_is_not_an_image() {
        let dir = TempDir::new().unwrap();
        for name in [".env", "spec.pdf"] {
            write_file_in(dir.path(), name, "secret");
        }
        for image in [
            "![x](.env)",
            "![x](spec.pdf)",
            "![x](.env?v=1)",
            "![x](%2Eenv)",
            "![x](nope.txt)",
        ] {
            let err = refused_image(dir.path(), &among_text(image)).await;
            assert!(
                err.starts_with("index.md: Refusing to upload ")
                    && err.contains("must have one of the extensions"),
                "{image}: {err}"
            );
        }
        let err = refused_image(dir.path(), &among_text("![x](gone.png)")).await;
        assert!(
            err.starts_with("index.md: Failed to read image file ")
                && err.contains("it does not exist"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn push_refuses_an_image_among_text_over_the_size_limit() {
        let dir = TempDir::new().unwrap();
        let file = fs::File::create(dir.path().join("big.png")).unwrap();
        file.set_len(25 * 1024 * 1024 + 1).unwrap();
        let err = refused_image(dir.path(), &among_text("![x](big.png)")).await;
        assert!(
            err.starts_with("index.md: Refusing to upload ")
                && err.contains("more than the 25 MiB"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn push_refuses_an_absolute_or_outside_path_among_text() {
        let parent = TempDir::new().unwrap();
        write_file_in(parent.path(), "outside.png", TINY_PNG);
        let docs = parent.path().join("docs");
        fs::create_dir(&docs).unwrap();
        let absolute = parent
            .path()
            .join("outside.png")
            .display()
            .to_string()
            .replace('\\', "/");
        for image in [
            format!("![x]({absolute})"),
            format!("![x]({})", absolute.replace('/', "%2F")),
            "![x](/nowhere/pic.png)".to_string(),
        ] {
            let err = refused_image(&docs, &among_text(&image)).await;
            assert!(
                err.starts_with("index.md: Refusing the absolute image path"),
                "{image}: {err}"
            );
        }
        for image in [
            "![x](../outside.png)",
            "![x](%2E%2E/outside.png)",
            "![x](..%2Foutside.png?v=1)",
        ] {
            let err = refused_image(&docs, &among_text(image)).await;
            assert!(
                err.contains("resolves outside the pushed directory"),
                "{image}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_refuses_an_image_among_text_behind_a_link_leading_outside() {
        let outside = TempDir::new().unwrap();
        write_file_in(outside.path(), "pic.png", TINY_PNG);
        let dir = TempDir::new().unwrap();
        // The walk over the pages skips hidden entries, links among them.
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".assets")).unwrap();
        let err = refused_image(dir.path(), &among_text("![x](.assets/pic.png)")).await;
        assert!(
            err.contains("resolves outside the pushed directory"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn push_attaches_images_among_text_named_with_and_without_a_query_or_fragment() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "shot.png", TINY_PNG);
        write_file_in(dir.path(), "shot#2.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\nsee ![a](shot.png?v=1) and ![b](shot#2.png) and ![c](shot.png#top) here\n\n\
             ![d](shot.png)\n",
        );
        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        // `shot.png` once, however its references are written.
        assert_eq!(plan.counts.attachments_uploaded, 2);
    }

    #[tokio::test]
    async fn push_refuses_two_files_of_one_name_among_text_and_in_a_block() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "a/x.png", "one");
        write_file_in(dir.path(), "b/x.png", "two");
        write_file_in(
            dir.path(),
            "index.md",
            "# Home\n\nsee ![a](a/x.png) here\n\n![b](b/x.png)\n",
        );
        let err = plan_push(None, default_options(dir.path()))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("same attachment filename"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn push_does_not_upload_an_image_among_text_rewritten_after_planning() {
        let err = refused_after_planning_of("see ![x](img/x.png) here", |dir| {
            fs::write(dir.join("pushed/img/x.png"), b"SECRET").unwrap();
        })
        .await;
        assert!(err.contains("changed after it was checked"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_does_not_follow_a_link_put_in_place_of_an_image_among_text() {
        let err = refused_after_planning_of("see ![x](img/x.png) here", |dir| {
            fs::write(dir.join("outside/x.png"), b"png").unwrap();
            let image = dir.join("pushed/img/x.png");
            fs::remove_file(&image).unwrap();
            std::os::unix::fs::symlink(dir.join("outside/x.png"), image).unwrap();
        })
        .await;
        assert!(err.contains("a link, or something other than"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_does_not_follow_a_link_put_in_place_of_a_directory_of_an_image_among_text() {
        let err = refused_after_planning_of("see ![x](img/x.png) here", |dir| {
            fs::rename(dir.join("pushed/img"), dir.join("moved")).unwrap();
            std::os::unix::fs::symlink(dir.join("outside"), dir.join("pushed/img")).unwrap();
        })
        .await;
        assert!(err.contains("a link, or something other than"), "{err}");
    }

    // ── Updates, attachment updates, safety guards & conflicts ───────────────

    #[tokio::test]
    async fn update_existing_page_diffs_renames_updates_attachment_and_skips_redundant_put() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;

        let file_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "chart.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Renamed Title\n\nUpdated paragraph.\n\n![Chart](chart.png)\n",
        );

        let mut manifest = BTreeMap::new();
        manifest.insert(
            "500".to_string(),
            PushManifestEntry {
                title: "Old Title".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: Some(json!({"id": "500"})),
                space_key: Some("ENG".to_string()),
                version: Some(4),
                attachments: BTreeMap::from([(
                    "chart.png".to_string(),
                    ManifestAttachment {
                        id: "att50".to_string(),
                        file_id: Some(file_uuid.to_string()),
                        sha256: "sha256:0000".to_string(), // differs -> triggers attachment update!
                    },
                )]),
            },
        );
        // Also include an orphaned manifest entry to verify the non-destructive warning:
        manifest.insert(
            "501".to_string(),
            PushManifestEntry {
                title: "Removed Locally".to_string(),
                path: "removed.md".to_string(),
                parent_id: Some("500".to_string()),
                root: None,
                space_key: Some("ENG".to_string()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(dir.path(), &manifest).unwrap();

        let old_doc = markdown_to_adf("Old paragraph.\n").unwrap();
        mount_existing_page(
            &server,
            "500",
            "100",
            "Old Title",
            "current",
            4,
            None,
            serde_json::to_value(old_doc).unwrap(),
        )
        .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/500/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "att50",
                    "title": "chart.png",
                    "fileId": file_uuid,
                    "status": "current",
                    "pageId": "500",
                    "version": { "number": 1 }
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/attachments/att50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "att50",
                "title": "chart.png",
                "fileId": file_uuid,
                "status": "current",
                "pageId": "500",
                "version": { "number": 1 }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/wiki/rest/api/content/500/child/attachment/att50/data",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "att50",
                "title": "chart.png",
                "extensions": { "fileId": file_uuid },
                "version": { "number": 2 }
            })))
            .mount(&server)
            .await;

        // Respond on PUT with same version `4` so we also exercise the no-new-version `kept` warning!
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/500"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "500",
                "version": { "number": 4 }
            })))
            .mount(&server)
            .await;

        let api = test_api(&server);
        let mut opts = default_options(dir.path());
        opts.version_message = Some("Sync docs".to_string());

        // Also check offline dry-run planning on an existing page with updated attachment + rename:
        let offline_plan = plan_push(None, opts.clone()).await.unwrap();
        assert_eq!(offline_plan.counts.updated, 1);
        assert_eq!(offline_plan.counts.attachments_updated, 1);
        assert!(apply_push(&api, offline_plan, |_| {})
            .await
            .unwrap_err()
            .to_string()
            .contains("offline push plan"));

        let plan = plan_push(Some(&api), opts).await.unwrap();
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("removed.md") && w.contains("left untouched")));
        match &plan.pages[0].action {
            PlannedPageAction::Update {
                title_from,
                diff,
                attachments_to_update,
                ..
            } => {
                assert_eq!(title_from.as_deref(), Some("Old Title"));
                assert_eq!(attachments_to_update, &vec!["chart.png".to_string()]);
                let d = diff.as_deref().unwrap();
                assert!(
                    d.contains("-Old paragraph.") && d.contains("+Updated paragraph."),
                    "{d}"
                );
            }
            other => panic!("expected Update, got {other:?}"),
        }

        let report = apply_push(&api, plan, |_| {}).await.unwrap();
        assert_eq!(report.counts.updated, 1);
        assert_eq!(report.counts.attachments_updated, 1);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("without creating a new version")));
        let saved = read_manifest(dir.path()).unwrap();
        assert_eq!(saved["500"].root, Some(json!({"id": "500"})));
        assert!(saved.contains_key("501")); // orphaned entry preserved!
    }

    #[tokio::test]
    async fn safety_guards_refuse_conflicts_drafts_detached_comments_media_and_server_dc() {
        // 1. Server/DC PAT client is refused upfront:
        let server = MockServer::start().await;
        let pat_client = AtlassianClient::from_credentials(&AtlassianCredentials {
            instance_url: server.uri(),
            auth: AtlassianAuth::Bearer {
                token: "pat-token".into(),
            },
        })
        .unwrap();
        let pat_api = ConfluenceApi::new(pat_client);
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# Title\n\nHello.\n");
        assert!(plan_push(Some(&pat_api), default_options(dir.path()))
            .await
            .is_err());

        mount_space(&server, "ENG", "100").await;
        let api = test_api(&server);

        // 2. Title collision with an existing external page on new page:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "9999", "title": "Title", "status": "current"}]
            })))
            .mount(&server)
            .await;
        let err = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("9999"), "{err:#}");

        // 3. Version conflict, live doc digest conflict, editor draft, inline comment, unknown media, cross-space, cross-site:
        let s2 = MockServer::start().await;
        mount_space(&s2, "ENG", "100").await;
        mount_free_titles(&s2, "100").await;
        let api2 = test_api(&s2);

        let tracked_dir = TempDir::new().unwrap();
        write_file_in(
            tracked_dir.path(),
            "index.md",
            "# Page\n\nReplacement text.\n",
        );
        let mut manifest = BTreeMap::new();
        manifest.insert(
            "600".to_string(),
            PushManifestEntry {
                title: "Page".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: None,
                space_key: Some("ENG".to_string()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(tracked_dir.path(), &manifest).unwrap();

        // Remote is at version 3, carrying an open inline comment annotation AND an unpublished editor draft!
        let annotated_adf = json!({
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{
                    "type": "text",
                    "text": "Original highlighted phrase",
                    "marks": [{
                        "type": "annotation",
                        "attrs": {
                            "id": "marker-1",
                            "annotationType": "inlineComment"
                        }
                    }]
                }]
            }]
        });
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/600"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "600",
                "title": "Page",
                "status": "current",
                "spaceId": "100",
                "parentId": "888",
                "version": { "number": 3 },
                "body": {
                    "atlas_doc_format": {
                        "value": serde_json::to_string(&annotated_adf).unwrap()
                    }
                }
            })))
            .mount(&s2)
            .await;

        // Higher-priority mock for `get-draft=true` returning an unpublished draft:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/600"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "600",
                "title": "Unpublished Draft Title",
                "status": "draft",
                "spaceId": "100",
                "body": {
                    "atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                    }
                }
            })))
            .with_priority(1)
            .mount(&s2)
            .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/600/inline-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "c1",
                    "status": "current",
                    "resolutionStatus": "open",
                    "properties": {
                        "inlineMarkerRef": "marker-1",
                        "inlineOriginalSelection": "Original highlighted phrase"
                    }
                }]
            })))
            .mount(&s2)
            .await;

        // Version conflict refused first:
        let mut opts = default_options(tracked_dir.path());
        opts.parent_id = Some("777".to_string());
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "777",
                "title": "Parent",
                "status": "current",
                "spaceId": "100"
            })))
            .mount(&s2)
            .await;
        let err = plan_push(Some(&api2), opts.clone()).await.unwrap_err();
        assert!(format!("{err:#}").contains("version conflict"), "{err:#}");

        // With `ignore_version: true`, open inline comment detachment is refused next:
        opts.ignore_version = true;
        let err = plan_push(Some(&api2), opts.clone()).await.unwrap_err();
        assert!(format!("{err:#}").contains("--detach-comments"), "{err:#}");

        // With `detach_comments: true`, unpublished editor draft is refused next:
        opts.detach_comments = true;
        let err = plan_push(Some(&api2), opts.clone()).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("--overwrite-editor-draft"),
            "{err:#}"
        );

        // With `overwrite_editor_draft: true`, all three emit warnings and plan succeeds!
        opts.overwrite_editor_draft = true;
        let plan = plan_push(Some(&api2), opts.clone()).await.unwrap();
        assert_eq!(plan.counts.updated, 1);
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("overwriting version 3")));
        assert!(plan.warnings.iter().any(|w| w.contains("has parent 888")));

        // `UNKNOWN_MEDIA_ID` refused without `unlink_media`, allowed with `unlink_media: true`:
        write_file_in(
            tracked_dir.path(),
            "index.md",
            "# Page\n\n![broken](){id=UNKNOWN_MEDIA_ID collection=\"\"}\n",
        );
        let err = plan_push(Some(&api2), opts.clone()).await.unwrap_err();
        assert!(format!("{err:#}").contains("--unlink-media"), "{err:#}");
        opts.unlink_media = true;
        let plan = plan_push(Some(&api2), opts).await.unwrap();
        assert_eq!(plan.counts.updated, 1);
    }

    #[tokio::test]
    async fn live_doc_digest_cross_site_cross_space_and_status_mismatch_checks() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_space(&server, "OTHER", "200").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);

        // 1. Cross-site `instance` on tracked page refused:
        let dir = TempDir::new().unwrap();
        write_file_in(
            dir.path(),
            "index.md",
            "---\ninstance: https://other-site.atlassian.net\npage_id: \"700\"\n---\n# T\n",
        );
        let mut m = BTreeMap::new();
        m.insert(
            "700".to_string(),
            PushManifestEntry {
                title: "T".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: None,
                space_key: Some("ENG".to_string()),
                version: None,
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(dir.path(), &m).unwrap();
        assert!(plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("does not match target site"));

        // 2. Frontmatter `page_id` disagreeing with `manifest.json` refused:
        write_file_in(dir.path(), "index.md", "---\npage_id: \"999\"\n---\n# T\n");
        assert!(plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("disagrees with manifest.json"));

        // 3. Live doc `digest` mismatch refused without `ignore_version`:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/700"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "700",
                "title": "T",
                "status": "current",
                "subtype": "live",
                "spaceId": "100",
                "version": { "number": 1 },
                "body": {
                    "atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                    }
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/700/inline-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        write_file_in(
            dir.path(),
            "index.md",
            "---\ndigest: stale-digest\n---\n# T\n\nBody.\n",
        );
        let err = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("live doc 700 has changed"),
            "{err:#}"
        );

        let mut ignore = default_options(dir.path());
        ignore.ignore_version = true;
        let plan = plan_push(Some(&api), ignore).await.unwrap();
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("overwriting live doc 700")));

        // 4. Existing page `status` mismatch refused:
        write_file_in(
            dir.path(),
            "index.md",
            "---\nstatus: draft\n---\n# T\n\nBody.\n",
        );
        assert!(plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("does not change an existing page's status"));

        // 5. Cross-space tracked page refused:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/701"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "701",
                "title": "Other Space Page",
                "status": "current",
                "spaceId": "200",
                "version": { "number": 1 },
                "body": {
                    "atlas_doc_format": {
                        "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                    }
                }
            })))
            .mount(&server)
            .await;
        m.clear();
        m.insert(
            "701".to_string(),
            PushManifestEntry {
                title: "Other Space Page".to_string(),
                path: "index.md".to_string(),
                parent_id: None,
                root: None,
                space_key: Some("ENG".to_string()),
                version: Some(1),
                attachments: BTreeMap::new(),
            },
        );
        write_manifest(dir.path(), &m).unwrap();
        write_file_in(dir.path(), "index.md", "# Other Space Page\n");
        assert!(plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("is in space OTHER, not ENG"));
    }

    // ── Cancellation & mid-run partial manifest persistence ──────────────────

    #[tokio::test]
    async fn cancellation_before_and_during_push_saves_completed_work_to_manifest() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "a.md", "# Page A\n\nFirst.\n");
        write_file_in(dir.path(), "b.md", "# Page B\n\nSecond.\n");

        // 1. Pre-cancelled before Pass 1 sends anything -> `NOTHING_SUBMITTED` & no manifest written:
        let plan_before = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        let err = interrupt::scope(cancelled(), apply_push(&api, plan_before, |_| {}))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("cancelled before anything was submitted"),
            "{err:#}"
        );
        assert!(!dir.path().join(MANIFEST_FILE).exists());

        // 2. Cancelled right as the first page creation responds -> Page A is saved in `manifest.json`!
        let token = CancellationToken::new();
        let cancel_on_first = crate::atlassian::interrupt::test_support::CancelOnRequest {
            token: token.clone(),
            response: ResponseTemplate::new(200).set_body_json(json!({
                "id": "1001",
                "title": "Page A",
                "status": "current",
                "spaceId": "100",
                "version": { "number": 1 }
            })),
        };
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(cancel_on_first)
            .mount(&server)
            .await;

        let plan_mid = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        let err = interrupt::scope(token, apply_push(&api, plan_mid, |_| {}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Created: 1001"), "{msg}");
        assert!(msg.contains("records the completed changes"), "{msg}");

        let partial = read_manifest(dir.path()).unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(partial["1001"].path, "a.md");
    }

    #[tokio::test]
    async fn unchanged_page_skips_write_only_version_and_live_doc_warnings() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);

        let mut same_adf = markdown_to_adf("Unchanged content.\n").unwrap();
        fill_missing_local_ids(&mut same_adf);

        // 1. Stale manifest version (1 vs remote 3) under `--ignore-version` on an
        //    unchanged page must NOT warn about overwriting version 3:
        mount_existing_page(
            &server,
            "500",
            "100",
            "Stable",
            "current",
            3,
            None,
            serde_json::to_value(&same_adf).unwrap(),
        )
        .await;

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# Stable\n\nUnchanged content.\n");
        write_manifest(
            dir.path(),
            &BTreeMap::from([(
                "500".to_string(),
                PushManifestEntry {
                    title: "Stable".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: Some(1),
                    attachments: BTreeMap::new(),
                },
            )]),
        )
        .unwrap();

        let mut opts = default_options(dir.path());
        opts.ignore_version = true;
        let plan = plan_push(Some(&api), opts).await.unwrap();
        assert_eq!(plan.counts.unchanged, 1);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

        // 2. Live doc without `digest` (and manifest `version: None`, frontmatter `version: 2`)
        //    emits NO warning when unchanged, and DOES warn when updated:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/501"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "501",
                "title": "Live Page",
                "status": "current",
                "subtype": "live",
                "spaceId": "100",
                "version": { "number": 2 },
                "body": {
                    "atlas_doc_format": {
                        "value": serde_json::to_string(&same_adf).unwrap()
                    }
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/501/inline-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        let live_dir = TempDir::new().unwrap();
        write_manifest(
            live_dir.path(),
            &BTreeMap::from([(
                "501".to_string(),
                PushManifestEntry {
                    title: "Live Page".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: None,
                    attachments: BTreeMap::new(),
                },
            )]),
        )
        .unwrap();

        // 2a. Unchanged live doc without `digest` -> no warning:
        write_file_in(
            live_dir.path(),
            "index.md",
            "---\nversion: 2\n---\n# Live Page\n\nUnchanged content.\n",
        );
        let unchanged_live = plan_push(Some(&api), default_options(live_dir.path()))
            .await
            .unwrap();
        assert_eq!(unchanged_live.counts.unchanged, 1);
        assert!(
            unchanged_live.warnings.is_empty(),
            "{:?}",
            unchanged_live.warnings
        );

        // 2b. Unchanged live doc with stale `digest` under `--ignore-version` -> no warning:
        write_file_in(
            live_dir.path(),
            "index.md",
            "---\ndigest: stale-digest\n---\n# Live Page\n\nUnchanged content.\n",
        );
        let mut ignore_live = default_options(live_dir.path());
        ignore_live.ignore_version = true;
        let unchanged_stale_digest = plan_push(Some(&api), ignore_live).await.unwrap();
        assert_eq!(unchanged_stale_digest.counts.unchanged, 1);
        assert!(
            unchanged_stale_digest.warnings.is_empty(),
            "{:?}",
            unchanged_stale_digest.warnings
        );

        // 2c. Modified live doc without `digest` -> emits `"live doc without a digest"` warning:
        write_file_in(
            live_dir.path(),
            "index.md",
            "---\nversion: 2\n---\n# Live Page\n\nUpdated live content.\n",
        );
        let updated_live = plan_push(Some(&api), default_options(live_dir.path()))
            .await
            .unwrap();
        assert_eq!(updated_live.counts.updated, 1);
        assert!(
            updated_live
                .warnings
                .iter()
                .any(|w| w.contains("live doc without a `digest`")),
            "{:?}",
            updated_live.warnings
        );
    }

    #[tokio::test]
    async fn skip_body_put_normalizes_stored_body_when_only_attachment_bytes_change() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);

        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "keep.png", TINY_PNG);
        write_file_in(dir.path(), "change.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# Root\n\nSee [Child](child.md#sec).\n\n![Keep](keep.png)\n\n![Change](change.png)\n",
        );
        write_file_in(
            dir.path(),
            "child.md",
            "# Child\n\n## Sec\n\n![Keep](keep.png)\n",
        );

        let keep_sha = sha256_file(&dir.path().join("keep.png")).unwrap();
        let fid_keep = "11111111-1111-1111-1111-111111111111";
        let fid_change = "22222222-2222-2222-2222-222222222222";
        let fid_child = "33333333-3333-3333-3333-333333333333";

        // Build the ADF `fill_missing_local_ids` would have written on initial push,
        // then mutate it the way Confluence Cloud does on save (inserting `/Child`
        // before `#sec` and populating `width`/`widthType`/`height` on `file` media):
        let mut base_root = markdown_to_adf(&format!(
            "See [Child]({}/wiki/spaces/ENG/pages/601#sec).\n\n![Keep](){{id={fid_keep} collection=contentId-600}}\n\n![Change](){{id={fid_change} collection=contentId-600}}\n",
            server.uri()
        ))
        .unwrap();
        fill_missing_local_ids(&mut base_root);
        let mut stored_root: Value = serde_json::from_str(
            &serde_json::to_string(&base_root)
                .unwrap()
                .replace("/pages/601#sec", "/pages/601/Child#sec"),
        )
        .unwrap();
        for idx in [1usize, 2usize] {
            stored_root["content"][idx]["attrs"]["width"] = json!(680);
            stored_root["content"][idx]["attrs"]["widthType"] = json!("pixel");
            stored_root["content"][idx]["content"][0]["attrs"]["width"] = json!(1);
            stored_root["content"][idx]["content"][0]["attrs"]["height"] = json!(1);
        }

        let mut base_child = markdown_to_adf(&format!(
            "## Sec\n\n![Keep](){{id={fid_child} collection=contentId-601}}\n"
        ))
        .unwrap();
        fill_missing_local_ids(&mut base_child);
        let mut stored_child = serde_json::to_value(&base_child).unwrap();
        stored_child["content"][1]["attrs"]["width"] = json!(680);
        stored_child["content"][1]["attrs"]["widthType"] = json!("pixel");
        stored_child["content"][1]["content"][0]["attrs"]["width"] = json!(1);
        stored_child["content"][1]["content"][0]["attrs"]["height"] = json!(1);

        mount_existing_page(
            &server,
            "600",
            "100",
            "Root",
            "current",
            2,
            None,
            stored_root,
        )
        .await;
        mount_existing_page(
            &server,
            "601",
            "100",
            "Child",
            "current",
            4,
            Some("600"),
            stored_child,
        )
        .await;

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/600/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    { "id": "att-keep", "title": "keep.png", "fileId": fid_keep, "version": { "number": 1 } },
                    { "id": "att-change", "title": "change.png", "fileId": fid_change, "version": { "number": 1 } }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/attachments/att-change"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "att-change",
                "title": "change.png",
                "fileId": fid_change,
                "pageId": "600",
                "status": "current",
                "version": { "number": 1 }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/601/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    { "id": "att-child", "title": "keep.png", "fileId": fid_child, "version": { "number": 1 } }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/wiki/rest/api/content/600/child/attachment/att-change/data",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "att-change",
                "title": "change.png",
                "extensions": { "fileId": fid_change },
                "version": { "number": 2 }
            })))
            .mount(&server)
            .await;

        write_manifest(
            dir.path(),
            &BTreeMap::from([
                (
                    "600".to_string(),
                    PushManifestEntry {
                        title: "Root".to_string(),
                        path: "index.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(2),
                        attachments: BTreeMap::from([
                            (
                                "keep.png".to_string(),
                                ManifestAttachment {
                                    id: "att-keep".to_string(),
                                    file_id: Some(fid_keep.to_string()),
                                    sha256: keep_sha.clone(),
                                },
                            ),
                            (
                                "change.png".to_string(),
                                ManifestAttachment {
                                    id: "att-change".to_string(),
                                    file_id: Some(fid_change.to_string()),
                                    sha256: "sha256:old-bytes".to_string(),
                                },
                            ),
                        ]),
                    },
                ),
                (
                    "601".to_string(),
                    PushManifestEntry {
                        title: "Child".to_string(),
                        path: "child.md".to_string(),
                        parent_id: Some("600".to_string()),
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(4),
                        attachments: BTreeMap::from([(
                            "keep.png".to_string(),
                            ManifestAttachment {
                                id: "att-child".to_string(),
                                file_id: Some(fid_child.to_string()),
                                sha256: keep_sha.clone(),
                            },
                        )]),
                    },
                ),
            ]),
        )
        .unwrap();

        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        assert_eq!(plan.counts.updated, 1);
        assert_eq!(plan.counts.unchanged, 1);
        let report = apply_push(&api, plan, |_| {}).await.unwrap();
        assert_eq!(report.counts.updated, 1);
        assert_eq!(report.counts.unchanged, 1);
        assert_eq!(report.counts.attachments_updated, 1);
        // No PUT /wiki/api/v2/pages/600 was sent because `skip_body_put` normalized
        // `stored_body` and saw the body was identical under the same `fileId`:
        assert!(server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() != "PUT"));
        assert_eq!(report.pages[0].version, Some(2));
        let saved = read_manifest(dir.path()).unwrap();
        assert_eq!(saved["600"].attachments["keep.png"].sha256, keep_sha);
        assert_eq!(
            saved["600"].attachments["change.png"].sha256,
            sha256_file(&dir.path().join("change.png")).unwrap()
        );
        assert_eq!(saved["601"].attachments["keep.png"].id, "att-child");
    }

    #[test]
    fn normalize_stored_for_push_handles_sized_duplicate_media_and_all_link_shapes() {
        let base = "https://site.test";
        let fid_unsized = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let fid_mixed = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";

        let written: AdfDocument = serde_json::from_value(json!({
            "version": 1,
            "type": "doc",
            "content": [
                {
                    "type": "paragraph",
                    "content": [
                        {
                            "type": "text",
                            "text": "plain",
                            "marks": [{
                                "type": "link",
                                "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/1002" }
                            }]
                        },
                        {
                            "type": "text",
                            "text": "frag",
                            "marks": [{
                                "type": "link",
                                "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/1002#intro" }
                            }]
                        }
                    ]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_unsized, "collection": "contentId-1" }
                    }]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_mixed, "collection": "contentId-1" }
                    }]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center", "width": 50, "widthType": "percentage" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_mixed, "collection": "contentId-1", "width": 100, "height": 80 }
                    }]
                }
            ]
        }))
        .unwrap();

        let stored = json!({
            "version": 1,
            "type": "doc",
            "extra_array": [1, "str"],
            "content": [
                {
                    "type": "paragraph",
                    "content": [
                        {
                            "type": "text",
                            "text": "plain",
                            "marks": [{
                                "type": "link",
                                "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/1002/Target+Slug" }
                            }]
                        },
                        {
                            "type": "text",
                            "text": "frag",
                            "marks": [{
                                "type": "link",
                                "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/1002/Target+Slug#intro" }
                            }]
                        },
                        {
                            "type": "text",
                            "text": "unmatched",
                            "marks": [
                                { "type": "link", "attrs": { "href": "https://other.test/wiki/spaces/ENG/pages/1002/Slug" } },
                                { "type": "link", "attrs": { "href": "https://site.test/wiki/spaces//pages/1002/Slug" } },
                                { "type": "link", "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/notnum/Slug" } },
                                { "type": "link", "attrs": { "href": "https://site.test/wiki/spaces/ENG/pages/9999/Slug" } }
                            ]
                        }
                    ]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center", "width": 680, "widthType": "pixel" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_unsized, "collection": "contentId-1", "width": 10, "height": 20 }
                    }]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center", "width": 680, "widthType": "pixel" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_mixed, "collection": "contentId-1", "width": 10, "height": 20 }
                    }]
                },
                {
                    "type": "mediaSingle",
                    "attrs": { "layout": "center", "width": 50, "widthType": "percentage" },
                    "content": [{
                        "type": "media",
                        "attrs": { "type": "file", "id": fid_mixed, "collection": "contentId-1", "width": 100, "height": 80 }
                    }]
                }
            ]
        });

        let out = normalize_stored_for_push(&stored, &written, "https://site.test/");
        let links = &out["content"][0]["content"];
        assert_eq!(
            links[0]["marks"][0]["attrs"]["href"],
            format!("{base}/wiki/spaces/ENG/pages/1002")
        );
        assert_eq!(
            links[1]["marks"][0]["attrs"]["href"],
            format!("{base}/wiki/spaces/ENG/pages/1002#intro")
        );
        assert_eq!(
            links[2]["marks"][0]["attrs"]["href"],
            "https://other.test/wiki/spaces/ENG/pages/1002/Slug"
        );
        assert_eq!(
            links[2]["marks"][1]["attrs"]["href"],
            "https://site.test/wiki/spaces//pages/1002/Slug"
        );
        assert_eq!(
            links[2]["marks"][2]["attrs"]["href"],
            "https://site.test/wiki/spaces/ENG/pages/notnum/Slug"
        );
        assert_eq!(
            links[2]["marks"][3]["attrs"]["href"],
            "https://site.test/wiki/spaces/ENG/pages/9999/Slug"
        );

        // `fid_unsized` stripped server-assigned dimensions:
        assert!(out["content"][1]["attrs"].get("width").is_none());
        assert!(out["content"][1]["content"][0]["attrs"]
            .get("width")
            .is_none());
        assert!(out["content"][1]["content"][0]["attrs"]
            .get("height")
            .is_none());
        // `fid_mixed` is shown twice: the first, unsized, lost the dimensions
        // Confluence added, and the second, sized, kept its own
        // (rust-works/jiraiya#988):
        assert!(out["content"][2]["attrs"].get("width").is_none());
        assert!(out["content"][2]["content"][0]["attrs"]
            .get("width")
            .is_none());
        assert_eq!(out["content"][3]["attrs"]["width"], 50);
        assert_eq!(out["content"][3]["content"][0]["attrs"]["width"], 100);
        assert_eq!(out["content"][3]["content"][0]["attrs"]["height"], 80);
    }

    #[tokio::test]
    async fn offline_existing_page_and_connected_edge_cases_cover_parents_renames_and_drafts() {
        // 1. Offline existing page with all 3 attachment states (upload, update, unchanged
        //    without `file_id`) + `unlink_media: true` warning + frontmatter `parent_id`:
        let offline_dir = TempDir::new().unwrap();
        write_file_in(offline_dir.path(), "new.png", TINY_PNG);
        write_file_in(offline_dir.path(), "chg.png", TINY_PNG);
        write_file_in(offline_dir.path(), "same.png", TINY_PNG);
        let same_sha = sha256_file(&offline_dir.path().join("same.png")).unwrap();
        write_file_in(
            offline_dir.path(),
            "index.md",
            "---\nparent_id: \"555\"\n---\n# New Offline Title\n\n![New](new.png)\n\n![Chg](chg.png)\n\n![Same](same.png)\n\n![broken](){id=UNKNOWN_MEDIA_ID collection=\"\"}\n",
        );
        write_file_in(
            offline_dir.path(),
            "top_new.md",
            "---\nparent_id: \"555\"\n---\n# Brand New With FM Parent\n\nBody.\n",
        );
        // Put ONLY `top_new.md` as root-free when testing frontmatter `parent_id`:
        // Here `index.md` is tracked in `manifest.json` so `index.md` gets `parent_id: "555"`:
        write_manifest(
            offline_dir.path(),
            &BTreeMap::from([(
                "800".to_string(),
                PushManifestEntry {
                    title: "Old Offline Title".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: Some(4),
                    attachments: BTreeMap::from([
                        (
                            "chg.png".to_string(),
                            ManifestAttachment {
                                id: "att-chg".to_string(),
                                file_id: None,
                                sha256: "sha256:stale".to_string(),
                            },
                        ),
                        (
                            "same.png".to_string(),
                            ManifestAttachment {
                                id: "att-same".to_string(),
                                file_id: None,
                                sha256: same_sha,
                            },
                        ),
                    ]),
                },
            )]),
        )
        .unwrap();

        let mut off_opts = default_options(offline_dir.path());
        off_opts.unlink_media = true;
        let off_plan = plan_push(None, off_opts).await.unwrap();
        assert_eq!(off_plan.counts.updated, 1);
        assert_eq!(off_plan.counts.created, 1);
        assert_eq!(off_plan.counts.attachments_uploaded, 1);
        assert_eq!(off_plan.counts.attachments_updated, 1);
        assert_eq!(
            off_plan.pages[0].parent,
            PlannedParent::Existing {
                id: "555".to_string()
            }
        );
        assert!(
            off_plan.warnings.iter().any(|w| w.contains("attachment")),
            "{:?}",
            off_plan.warnings
        );

        // 2. Connected checks:
        //    - New top-level page with frontmatter `parent_id: "555"` calls `check_parent`
        //    - Existing draft child page under a brand-new `index.md` parent emits both
        //      `PlannedParent::NewPage` warning and `draft_message_warning`
        //    - Existing page gaining a brand-new local image (`ImagePlan::Upload` in
        //      `plan_existing_page_images`)
        //    - Attribute-only ADF difference (`@@ ADF attributes/media updated @@`)
        //    - Renaming a `Current` page checks `title_holder` (allowed if holder in
        //      `pushed_id_set`, refused if external)
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        let api = test_api(&server);

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/555"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "555",
                "title": "FM Parent",
                "status": "current",
                "spaceId": "100"
            })))
            .mount(&server)
            .await;

        let conn_dir = TempDir::new().unwrap();
        write_file_in(conn_dir.path(), "added.png", TINY_PNG);
        write_file_in(
            conn_dir.path(),
            "index.md",
            "---\nparent_id: \"555\"\n---\n# Brand New Root\n\nBody.\n",
        );
        write_file_in(
            conn_dir.path(),
            "sub/index.md",
            "# Existing Draft Child\n\nEdited draft.\n\n![Added](../added.png)\n",
        );
        write_file_in(conn_dir.path(), "attr.md", "# Attr Page\n\nHello.\n");
        write_file_in(conn_dir.path(), "rename_a.md", "# Swapped Title\n\nBody.\n");
        write_file_in(conn_dir.path(), "rename_b.md", "# Fresh B Title\n\nBody.\n");

        mount_existing_page(
            &server,
            "810",
            "100",
            "Existing Draft Child",
            "draft",
            1,
            None,
            json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/810/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        // `attr.md` has stored ADF with an attr on `paragraph` that JFM does not carry (an
        // id that is a number) so `same_body` is `false` while JFM renders identical
        // `"Hello.\n"` -> empty `jfm_diff` fallback!
        mount_existing_page(
            &server,
            "815",
            "100",
            "Attr Page",
            "current",
            1,
            None,
            json!({
                "version": 1,
                "type": "doc",
                "content": [{
                    "type": "paragraph",
                    "attrs": { "localId": 1 },
                    "content": [{ "type": "text", "text": "Hello." }]
                }]
            }),
        )
        .await;
        mount_existing_page(
            &server,
            "820",
            "100",
            "Old A Title",
            "current",
            1,
            None,
            json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;
        mount_existing_page(
            &server,
            "821",
            "100",
            "Swapped Title",
            "current",
            1,
            None,
            json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;

        // `Swapped Title` is currently held by `821` (which IS in `pushed_id_set`), while
        // other titles are free:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .and(query_param("title", "Swapped Title"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{ "id": "821", "title": "Swapped Title", "status": "current" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        write_manifest(
            conn_dir.path(),
            &BTreeMap::from([
                (
                    "810".to_string(),
                    PushManifestEntry {
                        title: "Existing Draft Child".to_string(),
                        path: "sub/index.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::new(),
                    },
                ),
                (
                    "815".to_string(),
                    PushManifestEntry {
                        title: "Attr Page".to_string(),
                        path: "attr.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::new(),
                    },
                ),
                (
                    "820".to_string(),
                    PushManifestEntry {
                        title: "Old A Title".to_string(),
                        path: "rename_a.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::new(),
                    },
                ),
                (
                    "821".to_string(),
                    PushManifestEntry {
                        title: "Swapped Title".to_string(),
                        path: "rename_b.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::new(),
                    },
                ),
            ]),
        )
        .unwrap();

        let mut conn_opts = default_options(conn_dir.path());
        conn_opts.version_message = Some("sync note".to_string());
        let plan = plan_push(Some(&api), conn_opts).await.unwrap();
        assert_eq!(plan.counts.created, 1);
        assert_eq!(plan.counts.updated, 4);
        assert_eq!(plan.counts.attachments_uploaded, 1);
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("not moved under new parent \"index.md\"")),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("version message") || w.contains("draft")),
            "{:?}",
            plan.warnings
        );
        let attr_page = plan.pages.iter().find(|p| p.path == "attr.md").unwrap();
        match &attr_page.action {
            PlannedPageAction::Update { diff, .. } => {
                assert_eq!(
                    diff.as_deref(),
                    Some("@@ ADF attributes/media updated @@\n")
                );
            }
            other => panic!("expected Update, got {other:?}"),
        }

        // Now verify renaming an existing `Current` page to a title held by an EXTERNAL
        // page `999` is refused:
        let collide_server = MockServer::start().await;
        mount_space(&collide_server, "ENG", "100").await;
        mount_existing_page(
            &collide_server,
            "820",
            "100",
            "Old A Title",
            "current",
            1,
            None,
            json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{ "id": "999", "title": "Taken Externally", "status": "current" }]
            })))
            .mount(&collide_server)
            .await;

        let collide_dir = TempDir::new().unwrap();
        write_file_in(collide_dir.path(), "index.md", "# Taken Externally\n");
        write_manifest(
            collide_dir.path(),
            &BTreeMap::from([(
                "820".to_string(),
                PushManifestEntry {
                    title: "Old A Title".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: Some(1),
                    attachments: BTreeMap::new(),
                },
            )]),
        )
        .unwrap();
        let collide_err = plan_push(
            Some(&test_api(&collide_server)),
            default_options(collide_dir.path()),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{collide_err:#}").contains("999"),
            "{collide_err:#}"
        );
    }

    #[tokio::test]
    async fn mid_push_errors_and_pass2_cancellations_persist_partial_manifest() {
        // 1. Pass 1 second-page POST failure saves first created page in `manifest.json`:
        {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            let api = test_api(&server);

            let calls = Arc::new(AtomicUsize::new(0));
            struct FailSecondPost(Arc<AtomicUsize>);
            impl Respond for FailSecondPost {
                fn respond(&self, _req: &Request) -> ResponseTemplate {
                    if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                        ResponseTemplate::new(200).set_body_json(json!({
                            "id": "901",
                            "title": "A",
                            "status": "current",
                            "spaceId": "100",
                            "version": { "number": 1 }
                        }))
                    } else {
                        ResponseTemplate::new(500).set_body_string("boom")
                    }
                }
            }
            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/pages"))
                .respond_with(FailSecondPost(calls))
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(dir.path(), "a.md", "# A\n\nFirst.\n");
            write_file_in(dir.path(), "b.md", "# B\n\nSecond.\n");
            let plan = plan_push(Some(&api), default_options(dir.path()))
                .await
                .unwrap();
            let err = apply_push(&api, plan, |_| {}).await.unwrap_err();
            assert!(format!("{err:#}").contains("creating b.md"), "{err:#}");
            let saved = read_manifest(dir.path()).unwrap();
            assert_eq!(saved["901"].path, "a.md");
        }

        // 2. Pass 2 attachment upload error after Pass 1 created page saves `manifest.json`:
        {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            let api = test_api(&server);

            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/pages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "902",
                    "title": "Img Page",
                    "status": "current",
                    "spaceId": "100",
                    "version": { "number": 1 }
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/902/attachments"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/content/902/child/attachment"))
                .respond_with(ResponseTemplate::new(500).set_body_string("upload failed"))
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(dir.path(), "pic.png", TINY_PNG);
            write_file_in(dir.path(), "index.md", "# Img Page\n\n![Pic](pic.png)\n");
            let plan = plan_push(Some(&api), default_options(dir.path()))
                .await
                .unwrap();
            let err = apply_push(&api, plan, |_| {}).await.unwrap_err();
            assert!(
                format!("{err:#}").contains("uploading attachment \"pic.png\" to page 902"),
                "{err:#}"
            );
            let saved = read_manifest(dir.path()).unwrap();
            assert_eq!(saved["902"].path, "index.md");
        }

        // 3. Pass 2 page PUT error + Pass 2 cancellation right after attachment upload save
        //    both the page AND the uploaded attachment in `manifest.json`:
        {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            let api = test_api(&server);

            Mock::given(method("POST"))
                .and(path("/wiki/api/v2/pages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "903",
                    "title": "Put Fail",
                    "status": "current",
                    "spaceId": "100",
                    "version": { "number": 1 }
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/903/attachments"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/content/903/child/attachment"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "results": [{
                        "id": "att-903",
                        "title": "pic.png",
                        "extensions": { "fileId": "55555555-5555-5555-5555-555555555555" },
                        "version": { "number": 1 }
                    }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/pages/903"))
                .respond_with(ResponseTemplate::new(500).set_body_string("put failed"))
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(dir.path(), "pic.png", TINY_PNG);
            write_file_in(dir.path(), "index.md", "# Put Fail\n\n![Pic](pic.png)\n");
            let plan = plan_push(Some(&api), default_options(dir.path()))
                .await
                .unwrap();
            let err = apply_push(&api, plan, |_| {}).await.unwrap_err();
            assert!(format!("{err:#}").contains("updating page 903"), "{err:#}");
            let saved = read_manifest(dir.path()).unwrap();
            assert_eq!(saved["903"].attachments["pic.png"].id, "att-903");
        }

        // 4. Pass 2 cancellation:
        //    (a) After updating existing page 910, right before page 911 uploads its attachment
        //        -> hits pre-upload cancel check AND formats `Updated: 910` in `cancelled_summary`!
        //    (b) Right after attachment upload responds (before page PUT) -> hits post-upload
        //        cancel check!
        {
            let server = MockServer::start().await;
            mount_space(&server, "ENG", "100").await;
            mount_free_titles(&server, "100").await;
            let api = test_api(&server);

            mount_existing_page(
                &server,
                "910",
                "100",
                "First Existing",
                "current",
                1,
                None,
                json!({"version": 1, "type": "doc", "content": []}),
            )
            .await;
            mount_existing_page(
                &server,
                "911",
                "100",
                "Second Existing",
                "current",
                1,
                None,
                json!({"version": 1, "type": "doc", "content": []}),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/911/attachments"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
                .mount(&server)
                .await;

            let token = CancellationToken::new();
            let cancel_after_910 = crate::atlassian::interrupt::test_support::CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(200).set_body_json(json!({
                    "id": "910",
                    "title": "First Existing",
                    "status": "current",
                    "spaceId": "100",
                    "version": { "number": 2 }
                })),
            };
            Mock::given(method("PUT"))
                .and(path("/wiki/api/v2/pages/910"))
                .respond_with(cancel_after_910)
                .mount(&server)
                .await;

            let dir = TempDir::new().unwrap();
            write_file_in(dir.path(), "pic.png", TINY_PNG);
            write_file_in(dir.path(), "a.md", "# First Existing\n\nEdited A.\n");
            write_file_in(dir.path(), "b.md", "# Second Existing\n\n![Pic](pic.png)\n");
            write_manifest(
                dir.path(),
                &BTreeMap::from([
                    (
                        "910".to_string(),
                        PushManifestEntry {
                            title: "First Existing".to_string(),
                            path: "a.md".to_string(),
                            parent_id: None,
                            root: None,
                            space_key: Some("ENG".to_string()),
                            version: Some(1),
                            attachments: BTreeMap::new(),
                        },
                    ),
                    (
                        "911".to_string(),
                        PushManifestEntry {
                            title: "Second Existing".to_string(),
                            path: "b.md".to_string(),
                            parent_id: None,
                            root: None,
                            space_key: Some("ENG".to_string()),
                            version: Some(1),
                            attachments: BTreeMap::new(),
                        },
                    ),
                ]),
            )
            .unwrap();

            let plan = plan_push(Some(&api), default_options(dir.path()))
                .await
                .unwrap();
            let err = interrupt::scope(token, apply_push(&api, plan, |_| {}))
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("Created: none. Updated: 910."), "{msg}");
            assert_eq!(read_manifest(dir.path()).unwrap()["910"].version, Some(2));

            // (b) Cancel right as `911`'s attachment upload responds (before `PUT /pages/911`):
            let s2 = MockServer::start().await;
            mount_space(&s2, "ENG", "100").await;
            mount_free_titles(&s2, "100").await;
            mount_existing_page(
                &s2,
                "911",
                "100",
                "Second Existing",
                "current",
                1,
                None,
                json!({"version": 1, "type": "doc", "content": []}),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/911/attachments"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
                .mount(&s2)
                .await;
            let token2 = CancellationToken::new();
            Mock::given(method("POST"))
                .and(path("/wiki/rest/api/content/911/child/attachment"))
                .respond_with(crate::atlassian::interrupt::test_support::CancelOnRequest {
                    token: token2.clone(),
                    response: ResponseTemplate::new(200).set_body_json(json!({
                        "results": [{
                            "id": "att-911",
                            "title": "pic.png",
                            "extensions": { "fileId": "66666666-6666-6666-6666-666666666666" },
                            "version": { "number": 1 }
                        }]
                    })),
                })
                .mount(&s2)
                .await;

            let dir2 = TempDir::new().unwrap();
            write_file_in(dir2.path(), "pic.png", TINY_PNG);
            write_file_in(
                dir2.path(),
                "index.md",
                "# Second Existing\n\n![Pic](pic.png)\n",
            );
            write_manifest(
                dir2.path(),
                &BTreeMap::from([(
                    "911".to_string(),
                    PushManifestEntry {
                        title: "Second Existing".to_string(),
                        path: "index.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::new(),
                    },
                )]),
            )
            .unwrap();
            let api2 = test_api(&s2);
            let plan2 = plan_push(Some(&api2), default_options(dir2.path()))
                .await
                .unwrap();
            let err2 = interrupt::scope(token2, apply_push(&api2, plan2, |_| {}))
                .await
                .unwrap_err();
            assert!(
                err2.to_string().contains("records the completed changes"),
                "{err2:#}"
            );
            assert_eq!(
                read_manifest(dir2.path()).unwrap()["911"].attachments["pic.png"].id,
                "att-911"
            );
        }
    }

    #[tokio::test]
    async fn remaining_title_link_symlink_and_title_only_update_branches() {
        // 1. `normalize_stored_for_push` handles top-level `Array` and scalar JSON values:
        let empty_doc = AdfDocument::new();
        assert_eq!(
            normalize_stored_for_push(&json!([{"a": 1}, "b"]), &empty_doc, "https://site.test"),
            json!([{"a": 1}, "b"])
        );
        assert_eq!(
            plain_text_of_nodes(&[
                AdfNode::text("Heading"),
                AdfNode::hard_break(),
                AdfNode::text("Break"),
            ]),
            "Heading Break"
        );

        // 2. Query with no image path (`?query`), protocol-relative remote URL (`//...`), root
        //    `index.md` directory-name fallback, H1 with hard break, duplicate + `./` +
        //    case-insensitive `.md` link, and two manifest entries sharing `space_key`:
        let bad_img = TempDir::new().unwrap();
        write_file_in(bad_img.path(), "index.md", "# T\n\n![x](?only-query)\n");
        assert!(plan_push(None, default_options(bad_img.path()))
            .await
            .unwrap_err()
            .to_string()
            .contains("Refusing to upload `?only-query`"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Symlinked local image is refused:
            let sym_img = TempDir::new().unwrap();
            write_file_in(sym_img.path(), "real.png", TINY_PNG);
            symlink(
                sym_img.path().join("real.png"),
                sym_img.path().join("link.png"),
            )
            .unwrap();
            write_file_in(sym_img.path(), "index.md", "# T\n\n![s](link.png)\n");
            assert!(plan_push(None, default_options(sym_img.path()))
                .await
                .unwrap_err()
                .to_string()
                .contains("symbolic link"));

            // Symlinked `sub/index.md` is refused:
            let sym_sub = TempDir::new().unwrap();
            write_file_in(sym_sub.path(), "index.md", "# Root\n");
            write_file_in(sym_sub.path(), "sub/child.md", "# Child\n");
            symlink(
                sym_sub.path().join("index.md"),
                sym_sub.path().join("sub/index.md"),
            )
            .unwrap();
            assert!(plan_push(None, default_options(sym_sub.path()))
                .await
                .unwrap_err()
                .to_string()
                .contains("symbolic link"));
        }

        // 3. Title-only update (`title_changed && !body_changed` -> `diff: None`), remote
        //    attachment without `fileId` (`is_unchanged = false`), two manifest entries
        //    inferring `space_key`, and Pass 1 child with image + backward `.md` link:
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);

        let dir = TempDir::new().unwrap();
        let root_dir = dir.path().join("my-book");
        fs::create_dir_all(&root_dir).unwrap();
        write_file_in(&root_dir, "pic.png", TINY_PNG);
        // Root `index.md` has NO H1 and NO frontmatter title -> falls back to `"my-book"`!
        write_file_in(
            &root_dir,
            "index.md",
            "Same root text.\n\n![Remote](//cdn.example.com/pic.png)\n",
        );
        write_file_in(
            &root_dir,
            "second.md",
            "# Heading Break\n\n[one](./INDEX.MD) and [two](./INDEX.MD).\n\n![Pic](pic.png)\n",
        );
        write_file_in(
            &root_dir,
            "new_child.md",
            "# Brand Child\n\nBack to [root](index.md).\n\n![Pic](pic.png)\n",
        );

        let mut root_adf =
            markdown_to_adf("Same root text.\n\n![Remote](//cdn.example.com/pic.png)\n").unwrap();
        fill_missing_local_ids(&mut root_adf);
        mount_existing_page(
            &server,
            "950",
            "100",
            "Old Book Title",
            "current",
            2,
            None,
            serde_json::to_value(&root_adf).unwrap(),
        )
        .await;
        mount_existing_page(
            &server,
            "951",
            "100",
            "Heading Break",
            "current",
            1,
            Some("950"),
            json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;
        // Remote attachment on 951 has `fileId: null` and manifest also has `file_id: None`:
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/951/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{ "id": "att-951", "title": "pic.png", "version": { "number": 1 } }]
            })))
            .mount(&server)
            .await;

        let pic_sha = sha256_file(&root_dir.join("pic.png")).unwrap();
        write_manifest(
            &root_dir,
            &BTreeMap::from([
                (
                    "950".to_string(),
                    PushManifestEntry {
                        title: "Old Book Title".to_string(),
                        path: "index.md".to_string(),
                        parent_id: None,
                        root: None,
                        space_key: Some("ENG".to_string()),
                        version: Some(2),
                        attachments: BTreeMap::new(),
                    },
                ),
                (
                    "951".to_string(),
                    PushManifestEntry {
                        title: "Heading Break".to_string(),
                        path: "second.md".to_string(),
                        parent_id: Some("950".to_string()),
                        root: None,
                        space_key: Some("eng".to_string()),
                        version: Some(1),
                        attachments: BTreeMap::from([(
                            "pic.png".to_string(),
                            ManifestAttachment {
                                id: "att-951".to_string(),
                                file_id: None,
                                sha256: pic_sha,
                            },
                        )]),
                    },
                ),
            ]),
        )
        .unwrap();

        let mut opts = default_options(&root_dir);
        opts.space_key = None;
        let plan = plan_push(Some(&api), opts).await.unwrap();
        assert_eq!(plan.pages[0].title, "my-book");
        match &plan.pages[0].action {
            PlannedPageAction::Update {
                body_changed, diff, ..
            } => {
                assert!(!body_changed);
                assert!(diff.is_none());
            }
            other => panic!("expected Update, got {other:?}"),
        }
        assert_eq!(plan.pages[1].title, "Brand Child");
        assert_eq!(plan.pages[2].title, "Heading Break");
        // Verify `initial_create_adf` rewrites backward link to already-known `950`:
        let child_internal = &plan.internal[1];
        let create_doc = initial_create_adf(
            &child_internal.parsed,
            &server.uri(),
            "ENG",
            &[Some("950".to_string()), None, Some("951".to_string())],
        );
        assert!(serde_json::to_string(&create_doc)
            .unwrap()
            .contains("/wiki/spaces/ENG/pages/950"));
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    /// The `mediaInline` nodes of `adf`, by their `id`.
    fn inline_media_ids(adf: &AdfDocument) -> Vec<String> {
        fn walk(nodes: &[AdfNode], out: &mut Vec<String>) {
            for node in nodes {
                if node.node_type == "mediaInline" {
                    let id = node.attrs.as_ref().and_then(|a| a.get("id"));
                    out.push(id.and_then(Value::as_str).unwrap_or_default().to_string());
                }
                if let Some(children) = &node.content {
                    walk(children, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&adf.content, &mut out);
        out
    }

    #[tokio::test]
    async fn push_plans_an_upload_for_a_local_image_among_text() {
        // Issue rust-works/jiraiya#980: it was a link to the path, with a warning.
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "x.png", "png");
        write_file_in(dir.path(), "y.png", "png2");
        write_file_in(dir.path(), "z.png", "png3");
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\ntext ![a](x.png) more\n\n![b](x.png)\n\n\
             ## Head ![c](y.png)\n\n| a | b |\n|---|---|\n| ![d](z.png) | t |\n",
        );
        let (plan, warnings) = Box::pin(crate::atlassian::warnings::collect(plan_push(
            None,
            default_options(dir.path()),
        )))
        .await;
        let plan = plan.unwrap();

        // `x.png` once, for its two references.
        assert_eq!(plan.counts.attachments_uploaded, 3, "{plan:?}");
        let PlannedPageAction::Create {
            attachments_to_upload,
        } = &plan.pages[0].action
        else {
            panic!("{:?}", plan.pages[0].action);
        };
        assert_eq!(attachments_to_upload, &["x.png", "y.png", "z.png"]);
        assert!(
            !warnings.iter().any(|w| w.contains("so it is not uploaded")),
            "{warnings:?}"
        );
        // Told that it shows among the text, which is what it does.
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("is written as an inline image")),
            "{warnings:?}"
        );
        let parsed = &plan.internal[0].parsed;
        assert_eq!(
            inline_media_ids(&parsed.raw_adf).len(),
            3,
            "{:?}",
            parsed.raw_adf
        );
        // It is not a link, nor a stand-in for a file still to be uploaded.
        let json = serde_json::to_string(&parsed.raw_adf).unwrap();
        assert!(!json.contains(r#""href":"x.png""#), "{json}");
    }

    #[tokio::test]
    async fn push_keeps_an_image_inside_a_link_as_its_alt_text() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "x.png", "png");
        // The block image `f.png` is uploaded, as it was.
        write_file_in(dir.path(), "f.png", "png2");
        // There is no file for the others: none is looked up.
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\nsee ![b](x.png) here, ![d](https://example.com/d.png) and `![e](e.png)`\n\n\
             [![f](f.png)](https://example.com)\n\nsee [![g](g.png)](https://example.com)\n\n\
             [see ![h](h.png) now](https://example.com) and [big](x.png)\n\n\
             ![i](i.png){type=file id=abc collection=c}\n\n\
             ![b](){type=file id=abc collection=c}\n:::caption\n![k](k.png)\n:::\n\n\
             see ![l](){type=file id=abc collection=c}\n",
        );
        let mut options = default_options(dir.path());
        // The file images are of no page yet.
        options.unlink_media = true;
        let plan = plan_push(None, options).await.unwrap();

        assert_eq!(plan.counts.attachments_uploaded, 2, "{plan:?}");
        let json = serde_json::to_string(&plan.internal[0].parsed.raw_adf).unwrap();
        // An image in a link is its alt text, with the link.
        assert!(json.contains(r#""text":"g""#), "{json}");
        assert!(json.contains(r#""text":"see h now""#), "{json}");
    }

    #[tokio::test]
    async fn push_warns_of_an_image_in_a_link_that_it_does_not_upload() {
        let dir = TempDir::new().unwrap();
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\nsee [![g](g.png)](https://example.com) and [![](h.png)](https://example.com)\n",
        );
        let (plan, warnings) = Box::pin(crate::atlassian::warnings::collect(plan_push(
            None,
            default_options(dir.path()),
        )))
        .await;
        let plan = plan.unwrap();
        assert_eq!(plan.counts.attachments_uploaded, 0, "{plan:?}");
        for name in ["g.png", "h.png"] {
            assert!(
                warnings.iter().any(|w| w.starts_with(&format!(
                    "index.md: the image \"{name}\" is inside a link, which keeps only its alt text"
                ))),
                "{name}: {warnings:?}"
            );
        }
    }

    #[tokio::test]
    async fn push_does_not_warn_of_the_images_it_uploads() {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "shot.png", TINY_PNG);
        write_file_in(dir.path(), "my shot.png", TINY_PNG);
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\n![a](shot.png?v=1)\n\n![b](<my shot.png>)\n\n![c](shot.png \"title\")\n\n\
             > ![d](shot.png)\n\n- ![e](my%20shot.png)\n\nsee ![f](shot.png) and ![g](<my shot.png>)\n\n\
             [![h](shot.png)](https://example.com)\n",
        );
        let (plan, warnings) = Box::pin(crate::atlassian::warnings::collect(plan_push(
            None,
            default_options(dir.path()),
        )))
        .await;
        plan.unwrap();
        assert!(
            !warnings.iter().any(|w| w.contains("is inside a link")),
            "{warnings:?}"
        );
    }

    /// The title of the page whose only content is `markdown`, pushed with no
    /// title of its own into a folder named for the fallback.
    async fn title_of(markdown: &str) -> (String, usize) {
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "logo.png", TINY_PNG);
        write_file_in(dir.path(), "index.md", markdown);
        let plan = plan_push(None, default_options(dir.path())).await.unwrap();
        let blocks = plan.internal[0].parsed.raw_adf.content.len();
        (plan.pages[0].title.clone(), blocks)
    }

    #[tokio::test]
    async fn an_image_in_a_leading_heading_is_still_named_by_its_alt_text() {
        // The title was made of the alt text of the image, as the link it was.
        let (title, blocks) = title_of("# ![logo](logo.png) My Project\n\nBody.\n").await;
        assert_eq!(title, "logo My Project");
        assert_eq!(blocks, 1);
        let (title, _) = title_of("# ![logo](logo.png)\n\nBody.\n").await;
        assert_eq!(title, "logo");
        // With no alt text, the address.
        let (title, _) = title_of("# ![](logo.png) My Project\n\nBody.\n").await;
        assert_eq!(title, "logo.png My Project");
        // A heading that is not the leading one is kept, with its image.
        let (title, blocks) = title_of("# Name\n\n## ![logo](logo.png) Part\n").await;
        assert_eq!(title, "Name");
        assert_eq!(blocks, 1);
    }

    #[tokio::test]
    async fn push_warns_of_an_attachment_image_among_text() {
        let dir = TempDir::new().unwrap();
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\nsee ![a](attachment:a.png)\n",
        );
        let (plan, warnings) = Box::pin(crate::atlassian::warnings::collect(plan_push(
            None,
            default_options(dir.path()),
        )))
        .await;
        plan.unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("`attachment:a.png` is not embedded here")),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn push_keeps_the_attachment_image_a_page_holds_and_adds_none() {
        let server = MockServer::start().await;
        mount_space(&server, "ENG", "100").await;
        mount_free_titles(&server, "100").await;
        let api = test_api(&server);
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# T\n\n![a](attachment:a.png)\n");

        // A new page holds nothing yet.
        let err = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");

        let mut stored = markdown_to_adf("![a](attachment:a.png)\n\nOld text.\n").unwrap();
        fill_missing_local_ids(&mut stored);
        mount_existing_page(
            &server,
            "500",
            "100",
            "T",
            "current",
            3,
            None,
            serde_json::to_value(&stored).unwrap(),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/500"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "500", "version": {"number": 4}})),
            )
            .mount(&server)
            .await;
        write_file_in(
            dir.path(),
            "index.md",
            "# T\n\n![a](attachment:a.png)\n\nNew text.\n",
        );
        write_manifest(
            dir.path(),
            &BTreeMap::from([(
                "500".to_string(),
                PushManifestEntry {
                    title: "T".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: Some(3),
                    attachments: BTreeMap::new(),
                },
            )]),
        )
        .unwrap();

        let plan = plan_push(Some(&api), default_options(dir.path()))
            .await
            .unwrap();
        apply_push(&api, plan, |_| {}).await.unwrap();
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let body = sent[0]["body"]["value"].as_str().unwrap();
        assert!(body.contains("attachment:a.png"), "{body}");
        assert!(body.contains("New text."), "{body}");
    }

    #[tokio::test]
    async fn an_offline_push_plan_leaves_a_page_it_cannot_read_to_the_push() {
        // Issue rust-works/jiraiya#915: the page may hold the image already.
        let dir = TempDir::new().unwrap();
        write_file_in(dir.path(), "index.md", "# T\n\n![a](attachment:a.png)\n");
        write_manifest(
            dir.path(),
            &BTreeMap::from([(
                "500".to_string(),
                PushManifestEntry {
                    title: "T".to_string(),
                    path: "index.md".to_string(),
                    parent_id: None,
                    root: None,
                    space_key: Some("ENG".to_string()),
                    version: Some(3),
                    attachments: BTreeMap::new(),
                },
            )]),
        )
        .unwrap();

        let plan = plan_push(None, default_options(dir.path())).await.unwrap();

        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("`attachment:a.png` not checked against the page")),
            "{:?}",
            plan.warnings
        );
    }
}
